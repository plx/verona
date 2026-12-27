//! Parse, discover and render public command definitions (#180, #1276).

use std::{error::Error, fs, io::ErrorKind, path::Path};

use proptest::prelude::*;
use serde_json::json;
use tempfile::tempdir;
use verona_commands::{
    claude,
    command::{Command, CommandError},
    discover::{Cause, Origin, Problem, discover},
};
use verona_config::paths::StorageLayout;
use verona_prompt::template::TemplateDigest;
use verona_testkit::checkout::config_root;
use verona_types::error::ErrorChain;

const SOURCE: &str = "---\ndescription: Review changes.\nargument_hint: BRANCH\ncapabilities: [repo-guide]\ntool_grants: [read, grep]\nrole: reviewer\nresult_contract: {type: object, required: [summary]}\n---\nReview {{ args[0] }} and report a summary.\n";

#[test]
fn renders_scope_fields_and_identifies_the_complete_definition() {
    let path = Path::new("review.md");
    let command = Command::parse(path, SOURCE).unwrap();
    let rendered = command.render(&["topic".into()]).unwrap();
    assert_eq!(rendered.goal, "Review topic and report a summary.\n");
    assert_eq!(command.name().as_str(), "review");
    assert_eq!(command.metadata().argument_hint.as_deref(), Some("BRANCH"));
    assert_eq!(rendered.capabilities, ["repo-guide"]);
    assert_eq!(rendered.tool_grants, ["read", "grep"]);
    assert_eq!(rendered.role.unwrap().as_str(), "reviewer");
    assert_eq!(
        rendered.result_contract.unwrap(),
        json!({"type":"object","required":["summary"]})
    );
    assert_eq!(rendered.template.id.as_str(), "commands/review.md");
    assert_eq!(rendered.template.digest, TemplateDigest::of(SOURCE));
    let changed = SOURCE.replace("repo-guide", "another-guide");
    let other = Command::parse(path, &changed)
        .unwrap()
        .render(&["topic".into()])
        .unwrap();
    assert_eq!(rendered.goal, other.goal);
    assert_ne!(rendered.template.digest, other.template.digest);
    assert!(command.render(&[]).is_err());
}

#[test]
fn file_derived_references_keep_the_full_source_and_exact_filename() {
    use verona_commands::{agent::Agent, claude};
    use verona_prompt::template::TemplateRef;

    let source = "---\nname: worker\ndescription: Example.\n---\nRead $ARGUMENTS.\n";
    let sources = claude::Sources::default();
    let native = "---\ndescription: Example.\n---\nRead {{ args[0] }}.\n";
    // A dot or two dots are legal stems. The suffix stays on the last segment.
    for file in ["..md", "...md", "réview.v2.md"] {
        let path = Path::new(file);
        let command = Command::parse(path, native)
            .unwrap()
            .render(&["topic".into()])
            .unwrap();
        let agent = Agent::parse(path, native).unwrap();
        let imported = claude::command(path, source, &sources)
            .unwrap()
            .value
            .render(&[])
            .unwrap();
        let profile = claude::agent(path, source, &sources).unwrap().value;
        for (reference, prefix, file_source) in [
            (command.template, "commands", native),
            (agent.reference, "agents", native),
            (imported.template, "claude/commands", source),
            (profile.reference, "claude/agents", source),
        ] {
            let digest = TemplateDigest::of(file_source);
            let old = format!(r#"{{"id":"{prefix}/{file}","digest":"{digest}"}}"#);
            assert_eq!(serde_json::to_string(&reference).unwrap(), old);
            assert_eq!(
                serde_json::from_str::<TemplateRef>(&old).unwrap(),
                reference
            );
        }
    }
}

#[test]
fn reports_malformed_fields_schemas_and_goals() {
    let parse = |s: &str| Command::parse(Path::new("check.md"), s);
    assert!(matches!(
        parse("description: missing"),
        Err(CommandError::Delimiter("opening"))
    ));
    assert!(matches!(
        parse("---\ndescription: x"),
        Err(CommandError::Delimiter("closing"))
    ));
    assert!(matches!(
        parse("---\ndescription: x\ntool_grant: [write]\n---\nRun"),
        Err(CommandError::Yaml(_))
    ));
    assert!(matches!(
        parse("---\ndescription: x\nresult_contract: {type: typo}\n---\nRun"),
        Err(CommandError::Contract(_))
    ));
    assert!(matches!(
        parse("---\ndescription: x\n---\n{% if"),
        Err(CommandError::Template(_))
    ));
    assert!(matches!(
        parse("---\ndescription: x\n---\n  "),
        Err(CommandError::Empty("goal"))
    ));
    assert!(matches!(
        parse("---\ndescription: x\n---\n{% if args %}work{% endif %}")
            .unwrap()
            .render(&[]),
        Err(CommandError::Empty("rendered goal"))
    ));
}

#[test]
fn discovery_retains_both_origins_and_reports_individual_bad_files() {
    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    let project = root.path().join("project");
    let p = project.join(".verona/commands");
    let u = layout.config_dir().join("commands");
    fs::create_dir_all(&p).unwrap();
    assert!(
        discover(&layout, &config_root(&project), &|_, _| Ok(()))
            .commands
            .is_empty()
    );
    fs::create_dir_all(&u).unwrap();
    fs::write(p.join("bad.md"), "broken").unwrap();
    fs::write(p.join("review.md"), SOURCE).unwrap();
    fs::write(p.join("unrelated.txt"), "ignore").unwrap();
    fs::write(u.join("review.md"), SOURCE).unwrap();
    let found = discover(&layout, &config_root(&project), &|_, _| Ok(()));
    assert_eq!(
        found
            .commands
            .iter()
            .map(|c| (c.origin, c.command.name().as_str()))
            .collect::<Vec<_>>(),
        [(Origin::Project, "review"), (Origin::User, "review")]
    );
    assert_eq!(found.problems.len(), 1);
    assert_eq!(found.problems[0].path, p.join("bad.md"));
    assert!(matches!(found.problems[0].cause, Cause::Definition(_)));
}

#[test]
fn a_problem_names_its_file_and_returns_its_cause() {
    use verona_commands::{claude, registry::discover_local};

    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    let project = root.path().join("project");
    let native = project.join(".verona/commands/bad.md");
    let compatible = project.join(".claude/commands/bad.md");
    for file in [&native, &compatible] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "---\ndescription: [\n---\nbody").unwrap();
    }

    let found = discover(&layout, &config_root(&project), &|_, _| Ok(()));
    let [problem] = &found.problems[..] else {
        panic!("{found:?}");
    };
    assert_eq!(problem.to_string(), native.display().to_string());
    let cause = problem.source().expect("the cause");
    assert!(cause.is::<Cause>(), "{cause:?}");

    // The registry's lines name the file and then every cause.
    let sources = claude::Sources::default();
    let (_, issues) = discover_local(
        &layout,
        &config_root(&project),
        Some((None, &sources)),
        &|_, _| Ok(()),
    );
    let [first, second] = &issues[..] else {
        panic!("{issues:?}");
    };
    let expected = format!("{}: {}", native.display(), ErrorChain::new(cause));
    assert_eq!(*first, expected);
    assert!(
        first.contains(": invalid command frontmatter: error: line 1 column "),
        "{first}"
    );
    let imported = format!(
        "{}: invalid Claude frontmatter: error: line 1 column ",
        compatible.display()
    );
    assert!(second.starts_with(&imported), "{second}");
}

#[test]
fn a_problem_shows_its_path_on_one_line() {
    let problem = Problem {
        path: "a\nb\u{1b}.md".into(),
        cause: Cause::NotFile,
    };
    assert_eq!(problem.to_string(), r"a\nb\u001B.md");
}

#[cfg(unix)]
#[test]
fn discovery_keeps_both_directory_and_file_links_within_their_origin() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    let project = root.path().join("project");
    let commands = project.join(".verona/commands");
    let outside = root.path().join("outside");
    fs::create_dir_all(&commands).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("external.md"), SOURCE).unwrap();
    symlink(outside.join("external.md"), commands.join("file.md")).unwrap();
    fs::create_dir_all(layout.config_dir()).unwrap();
    symlink(&outside, layout.config_dir().join("commands")).unwrap();
    let found = discover(&layout, &config_root(&project), &|_, _| Ok(()));
    assert!(found.commands.is_empty());
    assert_eq!(found.problems.len(), 2);
    assert!(
        found
            .problems
            .iter()
            .all(|p| matches!(p.cause, Cause::Outside))
    );
}

#[test]
fn a_command_directory_that_does_not_exist_is_no_problem() {
    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    // A boundary that is missing too does not matter when nothing is in it.
    let found = discover(
        &layout,
        &config_root(&root.path().join("project")),
        &|_, _| Ok(()),
    );
    assert!(found.commands.is_empty());
    assert!(found.problems.is_empty(), "{:?}", found.problems);
}

#[cfg(unix)]
#[test]
fn a_dangling_link_reads_as_no_directory_but_as_a_broken_file() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    let project = root.path().join("project");
    let commands = project.join(".verona/commands");
    fs::create_dir_all(&commands).unwrap();
    fs::create_dir_all(layout.config_dir()).unwrap();
    symlink("nowhere", layout.config_dir().join("commands")).unwrap();
    symlink("nowhere.md", commands.join("broken.md")).unwrap();
    let found = discover(&layout, &config_root(&project), &|_, _| Ok(()));
    let [problem] = found.problems.as_slice() else {
        panic!("{:?}", found.problems)
    };
    assert_eq!(problem.path, commands.join("broken.md"));
    assert!(matches!(&problem.cause, Cause::Io(err) if err.kind() == ErrorKind::NotFound));
}

#[test]
fn the_reason_without_values_names_the_field_and_never_its_value() {
    let native = |source| Cause::from(Command::parse(Path::new("a.md"), source).unwrap_err());
    let claude = |source| {
        let imported = claude::command(Path::new("a.md"), source, &claude::Sources::default());
        Cause::from(imported.unwrap_err())
    };
    for (cause, reason) in [
        (
            native("private"),
            "expected opening YAML frontmatter delimiter on its own line",
        ),
        (
            native("---\ndescription: x\nrole: [private]\n---\nx"),
            "invalid front matter at line 3",
        ),
        (
            native("---\ndescription: x\nroles: private\n---\nx"),
            "unrecognized field roles at line 3",
        ),
        (
            native("---\ndescription: x\nresult_contract: {type: private}\n---\nx"),
            "invalid field result_contract",
        ),
        (
            native("---\ndescription: x\n---\n{{ private"),
            "invalid template",
        ),
        (
            claude("---\nhooks: private\npaths: private\n---\nx"),
            "Verona does not support hooks, paths",
        ),
        (
            claude("---\narguments: private-name\n---\nx"),
            "missing or invalid field arguments",
        ),
        (
            claude("Run !`private`"),
            "Verona does not support dynamic shell injection",
        ),
    ] {
        assert_eq!(cause.without_values(), reason);
    }
}

#[cfg(unix)]
#[test]
fn a_command_directory_outside_its_origin_is_refused_as_a_whole() {
    let root = tempdir().unwrap();
    let layout = StorageLayout::under_home(root.path().join("home"));
    let commands = root.path().join("project/.verona/commands");
    let outside = root.path().join("outside");
    fs::create_dir_all(commands.parent().unwrap()).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("external.md"), SOURCE).unwrap();
    std::os::unix::fs::symlink(&outside, &commands).unwrap();
    let found = discover(
        &layout,
        &config_root(&root.path().join("project")),
        &|_, _| Ok(()),
    );
    assert!(found.commands.is_empty());
    let [problem] = found.problems.as_slice() else {
        panic!("{:?}", found.problems)
    };
    assert_eq!(problem.path, commands);
    assert!(matches!(problem.cause, Cause::Outside));
}

proptest! {
    #[test]
    fn arguments_are_data_and_identity_survives_arbitrary_render_inputs(arg in any::<String>(), crlf in any::<bool>()) {
        let mut source = "---\ndescription: echo\n---\narg=[{{ args[0] }}]".to_owned();
        if crlf { source = source.replace('\n', "\r\n"); }
        let command = Command::parse(Path::new("echo.md"), &source).unwrap();
        let rendered = command.render(std::slice::from_ref(&arg)).unwrap();
        prop_assert_eq!(rendered.goal, format!("arg=[{arg}]"));
        prop_assert_eq!(rendered.template.digest, TemplateDigest::of(&source));
    }
}
