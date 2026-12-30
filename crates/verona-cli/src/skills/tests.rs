//! Skill source precedence for startup and doctor (#1019).

use std::{fs, path::Path};

use tempfile::tempdir;
use verona_instructions::layouts::HarnessSources;
use verona_model::id::ObjectRef;
use verona_skills::{
    discover::Cause,
    snapshot::{DEFAULT_LISTING_BYTES, Inclusion, Snapshot},
};

use super::*;

fn install(root: &Path, description: &str) {
    for name in ["guide", "broken"] {
        let package = root.join(name);
        fs::create_dir_all(&package).unwrap();
        let document = if name == "guide" {
            format!("---\nname: guide\ndescription: {description}\n---\nInstructions")
        } else {
            "missing front matter".to_owned()
        };
        fs::write(package.join("SKILL.md"), document).unwrap();
    }
}

fn check(
    layout: &StorageLayout,
    plan: &SearchPlan,
    homes: &HarnessHomes,
    sources: HarnessSources,
    expected: &[&Path],
) -> Snapshot {
    let paths = plan.harness_layouts(homes, sources);
    let found = discover(layout, plan, homes, &paths, &|_, _| Ok(()));
    let snapshot = Snapshot::capture(&found, DEFAULT_LISTING_BYTES, |manual, _| {
        Ok::<_, std::convert::Infallible>(ObjectRef::of(manual.body.as_bytes()))
    })
    .unwrap();
    let name = "guide".parse().unwrap();
    assert_eq!(
        snapshot.listed(&name).map(|entry| entry.path.clone()),
        expected.first().map(|root| root.join("guide/SKILL.md")),
    );
    assert_eq!(snapshot.available.len(), expected.len());
    assert_eq!(found.problems.len(), expected.len());
    for (index, root) in expected.iter().enumerate() {
        let entry = &snapshot.available[index];
        assert_eq!(entry.path, root.join("guide/SKILL.md"));
        assert_eq!(
            entry.inclusion,
            if index == 0 {
                Inclusion::Listed
            } else {
                Inclusion::Shadowed
            }
        );
        let problem = &found.problems[index];
        assert_eq!(problem.path, root.join("broken/SKILL.md"));
        assert!(matches!(problem.cause, Cause::Format(_)));
    }
    snapshot
}

#[test]
fn nearest_project_wins_then_native_shared_codex_and_claude() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("repo");
    let cwd = project.join("crates/tool");
    fs::create_dir_all(&cwd).unwrap();
    let layout = StorageLayout::under_home(root.join("verona"));
    let plan = SearchPlan::new(&cwd, Some(&project), None).unwrap();
    let homes = HarnessHomes::under(root.join("home"));
    let all = HarnessSources::default();
    let user = layout.config_dir().join("skills");
    let native = project.join(".verona/skills");
    let shared = project.join(".agents/skills");
    let codex = project.join(".codex/skills");
    let claude = project.join(".claude/skills");
    let nearer = cwd.join(".claude/skills");
    let verify = |sources, roots: &[&Path]| {
        check(&layout, &plan, &homes, sources, roots);
    };
    install(&user, "User");
    install(&codex, "Codex");
    install(&claude, "Claude");
    verify(all, &[&codex, &claude, &user]);
    verify(
        HarnessSources {
            codex: false,
            ..all
        },
        &[&claude, &user],
    );
    install(&shared, "Shared");
    verify(all, &[&shared, &codex, &claude, &user]);
    verify(
        HarnessSources {
            agents: false,
            ..all
        },
        &[&codex, &claude, &user],
    );
    install(&native, "Native");
    verify(all, &[&native, &shared, &codex, &claude, &user]);
    install(&nearer, "Closer");
    verify(all, &[&nearer, &native, &shared, &codex, &claude, &user]);
    verify(
        HarnessSources {
            agents: false,
            codex: false,
            claude: false,
        },
        &[&native, &user],
    );
}

#[test]
fn user_config_wins_then_codex_claude_and_shared_even_with_relocated_homes() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("repo");
    fs::create_dir(&project).unwrap();
    let layout = StorageLayout::under_home(root.join("verona"));
    let plan = SearchPlan::new(&project, Some(&project), None).unwrap();
    let home = root.join("home");
    let homes = HarnessHomes::under(&home);
    let shared = home.join(".agents/skills");
    let codex = home.join(".codex/skills");
    let claude = home.join(".claude/skills");
    install(&shared, "Shared");
    install(&claude, "Claude");
    install(&codex, "Codex");
    let all = HarnessSources::default();
    let original = check(&layout, &plan, &homes, all, &[&codex, &claude, &shared]);
    assert!(
        original
            .available
            .iter()
            .all(|entry| entry.boundary == home)
    );

    // Leave the conventional directories populated. They no longer participate.
    let moved_codex = root.join("codex");
    let moved_claude = root.join("claude");
    let homes = homes
        .with_codex_dir(&moved_codex)
        .with_claude_dir(&moved_claude);
    let codex = moved_codex.join("skills");
    let claude = moved_claude.join("skills");
    install(&codex, "Moved Codex");
    install(&claude, "Moved Claude");
    let verify = |sources, roots: &[&Path]| check(&layout, &plan, &homes, sources, roots);
    let moved = verify(all, &[&codex, &claude, &shared]);
    assert_eq!(moved.available[0].boundary, moved_codex);
    assert_eq!(moved.available[1].boundary, moved_claude);
    assert_eq!(moved.available[2].boundary, home);
    let no_codex = HarnessSources {
        codex: false,
        ..all
    };
    verify(no_codex, &[&claude, &shared]);
    verify(
        HarnessSources {
            claude: false,
            ..no_codex
        },
        &[&shared],
    );
    let native = layout.config_dir().join("skills");
    install(&native, "Native");
    verify(all, &[&native, &codex, &claude, &shared]);
}
