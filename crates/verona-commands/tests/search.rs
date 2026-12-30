//! Which files a search for definitions finds, and how often (#1372).

#![cfg(test)]

use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::{TempDir, tempdir};
use verona_commands::{
    claude::{Report, Sources, discover_agents, discover_commands},
    discover::{self, Cause, LocatedAgent, MAX_ENTRIES, MAX_LEVELS, Origin, Problem},
};
use verona_config::paths::StorageLayout;
use verona_testkit::checkout::config_root;

/// A temporary directory and its canonical path.
fn root() -> (TempDir, PathBuf) {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    (temp, root)
}

/// Writes an agent for Claude Code. Verona does not use its field `color`.
fn agent(path: PathBuf, name: &str) -> PathBuf {
    write(
        path,
        &format!("---\nname: {name}\ndescription: Help.\ncolor: red\n---\nHelp."),
    )
}

fn write(path: PathBuf, text: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    path
}

fn find(project: &Path, personal: Option<&Path>) -> Report<LocatedAgent> {
    discover_agents(
        &config_root(project),
        &[project.to_owned()],
        personal,
        &Sources::default(),
        &|_, _| Ok(()),
    )
}

fn paths(report: &Report<LocatedAgent>) -> Vec<&Path> {
    report
        .definitions
        .iter()
        .map(|d| d.path.as_path())
        .collect()
}

/// The path and the reason of each problem.
fn refused(problems: &[Problem]) -> Vec<(&Path, String)> {
    problems
        .iter()
        .map(|p| (p.path.as_path(), p.cause.without_values()))
        .collect()
}

#[test]
fn agents_in_subdirectories_are_found_after_the_files_above_them() {
    let (_temp, project) = root();
    let agents = project.join(".claude/agents");
    // Sorted by path alone, the files in `a` come first.
    let expected = [
        agent(agents.join("z.md"), "same"),
        agent(agents.join("a/m.md"), "same"),
        agent(agents.join("b/m.md"), "other"),
        agent(agents.join("a/a/m.md"), "deep"),
    ];
    write(agents.join("a/notes.txt"), "Not an agent.");
    let report = find(&project, None);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(paths(&report), expected);
    // The directory has no part in the name.
    let names = report.definitions.iter().map(|d| d.agent.name.as_str());
    assert_eq!(names.collect::<Vec<_>>(), ["same", "same", "other", "deep"]);
}

#[test]
fn verona_agents_come_from_the_directory_itself() {
    let (_temp, root) = root();
    let layout = StorageLayout::under_home(root.join("home"));
    let project = root.join("project");
    let text = "---\ndescription: Help.\n---\nHelp.";
    let agents = project.join(".verona/agents");
    let top = write(agents.join("top.md"), text);
    write(agents.join("sub/below.md"), text);
    let found = discover::discover_agents(
        &layout,
        &config_root(&project),
        std::slice::from_ref(&project),
        &|_, _| Ok(()),
    );
    assert!(found.problems.is_empty(), "{:?}", found.problems);
    let found: Vec<_> = found.agents.into_iter().map(|a| a.path).collect();
    assert_eq!(found, [top]);
}

#[test]
fn a_search_has_a_limit_on_levels() {
    let (_temp, project) = root();
    let mut directory = project.join(".claude/agents");
    let mut expected = Vec::new();
    for level in 0..=MAX_LEVELS {
        expected.push(agent(directory.join("a.md"), &format!("level-{level}")));
        directory.push("sub");
    }
    agent(directory.join("a.md"), "too-deep");
    let report = find(&project, None);
    assert_eq!(paths(&report), expected);
    let reason = "a directory more than 8 levels down is not searched".to_owned();
    assert_eq!(refused(&report.problems), [(directory.as_path(), reason)]);
}

#[test]
fn a_search_has_a_limit_on_files_and_keeps_the_ones_above() {
    let (_temp, project) = root();
    let agents = project.join(".claude/agents");
    let top = agent(agents.join("top.md"), "top");
    let first = agent(agents.join("a/first.md"), "first");
    let full = agents.join("b");
    fs::create_dir(&full).unwrap();
    // With the two agents and the two directories, this is one too many.
    let extra: Vec<_> = (0..MAX_ENTRIES - 3)
        .map(|n| full.join(n.to_string()))
        .collect();
    for path in &extra {
        fs::write(path, "").unwrap();
    }
    let report = find(&project, None);
    assert_eq!(paths(&report), [&*top, &*first]);
    let reason = "the search ends here, at its limit of 10000 files and directories".to_owned();
    assert_eq!(refused(&report.problems), [(full.as_path(), reason)]);

    fs::remove_file(&extra[0]).unwrap();
    let report = find(&project, None);
    assert_eq!(paths(&report), [&*top, &*first]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

#[cfg(unix)]
#[test]
fn a_linked_directory_is_reported_and_not_searched() {
    use std::os::unix::fs::symlink;
    let (_temp, root) = root();
    let project = root.join("project");
    let agents = project.join(".claude/agents");
    let top = agent(agents.join("top.md"), "top");
    agent(root.join("outside/a.md"), "outside");
    agent(project.join("shared/a.md"), "shared");
    symlink(root.join("outside"), agents.join("outside")).unwrap();
    symlink(project.join("shared"), agents.join("shared")).unwrap();
    // This one goes in a circle.
    fs::create_dir(agents.join("sub")).unwrap();
    symlink(&agents, agents.join("sub/up")).unwrap();
    // A link to a file that is no definition is nobody's problem.
    symlink("top.md", agents.join("notes.txt")).unwrap();
    // A file below a subdirectory must stay inside the project too.
    symlink(root.join("outside/a.md"), agents.join("sub/file.md")).unwrap();

    let report = find(&project, None);
    assert_eq!(paths(&report), [top]);
    let linked = "a linked directory is not searched";
    let outside = "resolves outside the project or user directory that holds it";
    let expected = [
        ("outside", linked),
        ("shared", linked),
        ("sub/up", linked),
        ("sub/file.md", outside),
    ]
    .map(|(path, reason)| (agents.join(path), reason.to_owned()));
    let found = refused(&report.problems);
    let found: Vec<_> = found.into_iter().map(|(p, r)| (p.to_owned(), r)).collect();
    assert_eq!(found, expected);
}

#[test]
fn the_files_of_a_home_directory_that_is_the_project_are_found_once() {
    let (_temp, home) = root();
    let personal = home.join(".claude");
    let good = agent(personal.join("agents/sub/good.md"), "good");
    let bad = write(personal.join("agents/bad.md"), "No front matter.");
    let command = write(personal.join("commands/help.md"), "Help.");
    // The user's directory leads outside this one, but the project does not.
    #[cfg(unix)]
    let shared = {
        let shared = agent(home.join("notes/shared.md"), "shared");
        let link = personal.join("agents/shared.md");
        std::os::unix::fs::symlink(shared, &link).unwrap();
        vec![link]
    };
    #[cfg(not(unix))]
    let shared = Vec::new();
    let expected = [shared, vec![good]].concat();

    let report = find(&home, Some(&personal));
    assert_eq!(paths(&report), expected);
    assert!(
        report
            .definitions
            .iter()
            .all(|d| d.origin == Origin::Project)
    );
    let warned: Vec<_> = report.warnings.iter().map(|w| w.path.clone()).collect();
    assert_eq!(warned, expected);
    let [problem] = &report.problems[..] else {
        panic!("{:?}", report.problems)
    };
    assert_eq!(problem.path, bad);

    let commands = discover_commands(
        &config_root(&home),
        Some(&personal),
        &Sources::default(),
        &|_, _| Ok(()),
    );
    let found: Vec<_> = commands.definitions.iter().map(|c| &c.path).collect();
    assert_eq!(found, [&command]);
}

#[cfg(unix)]
#[test]
fn a_file_with_several_links_is_one_agent_unless_the_path_names_it() {
    use std::os::unix::fs::symlink;
    let (_temp, root) = root();
    let layout = StorageLayout::under_home(root.join("home"));
    let project = root.join("project");
    let nested = project.join("nested");
    let imported = agent(project.join("shared.md"), "shared");
    let native = write(
        project.join("native.md"),
        "---\ndescription: Help.\n---\nHelp.",
    );
    for directory in [&nested, &project] {
        for (kind, target) in [("claude", &imported), ("verona", &native)] {
            let agents = directory.join(format!(".{kind}/agents"));
            fs::create_dir_all(&agents).unwrap();
            for name in ["a.md", "b.md"] {
                symlink(target, agents.join(name)).unwrap();
            }
        }
    }
    let directories = [nested.clone(), project.clone()];
    let report = discover_agents(
        &config_root(&project),
        &directories,
        None,
        &Sources::default(),
        &|_, _| Ok(()),
    );
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(paths(&report), [nested.join(".claude/agents/a.md")]);
    assert_eq!(report.warnings.len(), 1);

    let found = discover::discover_agents(
        &layout,
        &config_root(&project),
        &directories,
        &|_, _| Ok(()),
    );
    assert!(found.problems.is_empty(), "{:?}", found.problems);
    let found: Vec<_> = found.agents.into_iter().map(|a| a.path).collect();
    let expected = ["a.md", "b.md"].map(|name| nested.join(".verona/agents").join(name));
    assert_eq!(found, expected);
}

#[cfg(unix)]
#[test]
fn a_link_with_a_bad_name_does_not_cost_the_file_its_other_paths() {
    let (_temp, project) = root();
    let agents = project.join(".claude/agents");
    let good = agent(agents.join("good.md"), "good");
    // An agent's file name can have no space. This path comes first.
    let bad = agents.join("a b.md");
    std::os::unix::fs::symlink("good.md", &bad).unwrap();
    // This file is bad under each of its names, so one report is enough.
    let broken = write(agents.join("x.md"), "No front matter.");
    std::os::unix::fs::symlink("x.md", agents.join("y.md")).unwrap();

    let report = find(&project, None);
    assert_eq!(paths(&report), [good]);
    let expected = [
        (&*bad, "the file name is not a valid name".to_owned()),
        (&*broken, "missing or invalid field name".to_owned()),
    ];
    assert_eq!(refused(&report.problems), expected);
}

#[cfg(unix)]
#[test]
fn a_file_that_the_project_refuses_still_loads_for_the_user() {
    use std::os::unix::fs::symlink;
    let (_temp, home) = root();
    let personal = home.join(".claude");
    // A repository of agents that offers them to its own sessions as well.
    let project = personal.join("agents");
    let own = agent(project.join("own.md"), "own");
    fs::create_dir(project.join(".claude")).unwrap();
    symlink(&project, project.join(".claude/agents")).unwrap();
    let shared = agent(personal.join("shared.md"), "shared");
    symlink(&shared, project.join("shared.md")).unwrap();

    let report = find(&project, Some(&personal));
    let linked = project.join(".claude/agents");
    let expected = [linked.join("own.md"), project.join("shared.md")];
    assert_eq!(paths(&report), expected, "{own:?}");
    let refused: Vec<_> = report
        .problems
        .iter()
        .filter(|p| matches!(p.cause, Cause::Outside))
        .map(|p| p.path.clone())
        .collect();
    assert_eq!(refused, [linked.join("shared.md")]);
}

#[cfg(unix)]
#[test]
fn a_refused_path_does_not_consume_a_later_eligible_path_to_the_same_directory() {
    let (_temp, project) = root();
    let outer = project.join(".claude/agents");
    let guide = agent(outer.join("guide.md"), "guide");
    let nested = project.join("nested");
    let personal = nested.join(".claude");
    fs::create_dir_all(&personal).unwrap();
    std::os::unix::fs::symlink(&outer, personal.join("agents")).unwrap();
    let report = discover_agents(
        &config_root(&project),
        &[nested.clone(), project.clone()],
        None,
        &Sources::default(),
        &|path, _| {
            if path.starts_with(&nested) {
                Err(std::io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(paths(&report), [guide]);
    assert_eq!(report.problems.len(), 1);
    assert_eq!(report.problems[0].path, personal.join("agents/guide.md"));
}
