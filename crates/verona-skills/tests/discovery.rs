//! Public Agent Skills format and discovery regressions (#179).

#![cfg(test)]

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use proptest::prelude::*;
use tempfile::tempdir;
use verona_skills::{
    discover::{Cause, Root, discover},
    skill::Skill,
};
use verona_types::error::ErrorChain;

fn file(name: &str, description: &str, extra: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n{extra}---\nBody\n")
}

fn install(root: &Path, name: &str, body: &str) -> PathBuf {
    let directory = root.join(name);
    fs::create_dir_all(&directory).expect("package");
    let path = directory.join("SKILL.md");
    fs::write(&path, body).expect("manifest");
    path
}

#[test]
fn accepted_metadata_and_body_retain_their_format() {
    let valid = include_str!("fixtures/review-notes/SKILL.md");
    for (text, newline) in [
        (valid.to_owned(), "\n"),
        (valid.replace('\n', "\r\n"), "\r\n"),
    ] {
        let skill = Skill::parse("review-notes", &text).expect("valid");
        assert_eq!(
            skill.metadata.description,
            "Compare review notes before editing a draft."
        );
        assert_eq!(skill.metadata.metadata["release"], "1.2");
        assert_eq!(skill.metadata.license.as_deref(), Some("MIT"));
        assert_eq!(
            skill.metadata.compatibility.as_deref(),
            Some("Requires Git.")
        );
        assert_eq!(skill.metadata.allowed_tools.as_deref(), Some("read grep"));
        assert!(
            skill
                .body
                .starts_with(&format!("# Compare notes{newline}{newline}"))
        );
        assert!(skill.body.contains(&format!("{newline}---{newline}")));
        assert!(skill.body.ends_with(newline));
    }
    let east = Skill::parse("資料", &file("資料", "非空", "")).expect("uncased letters");
    assert_eq!(east.metadata.name.as_str(), "資料");
    let composed =
        Skill::parse("cafe\u{301}", &file("café", "Crème", "")).expect("equivalent directory");
    assert_eq!(composed.metadata.name.as_str(), "café");
}

#[test]
fn format_errors_identify_the_failed_field_or_delimiter() {
    let examples = [
        ("x", "name: x".into(), "opening"),
        ("x", "---\nname: x\n".into(), "closing"),
        ("x", "---\nname: x\n---\n".into(), "description"),
        ("x", file("x", "[]", ""), "frontmatter"),
        ("x", file("x", "' '", ""), "description"),
        (
            "x",
            file("x", "loads", "compatibility: ''\n"),
            "compatibility",
        ),
        ("x", file("x", "loads", "metadata: [one]\n"), "frontmatter"),
        ("x", file("x", "loads", "unknown: item\n"), "unknown"),
        (
            "x",
            file("x", "loads", "description: duplicate\n"),
            "frontmatter",
        ),
        (
            "x",
            file("x", "loads", "allowed-tools: [read, edit]\n"),
            "frontmatter",
        ),
        ("lower", file("Upper", "loads", ""), "name"),
        ("local", file("other", "loads", ""), "directory"),
        (
            "bad-layout",
            include_str!("fixtures/bad-layout/SKILL.md").into(),
            "hyphen",
        ),
    ];
    for (directory, text, field) in examples {
        let err = Skill::parse(directory, &text).expect_err("rejected");
        let err = ErrorChain::new(&err).to_string();
        assert!(err.contains(field), "{field} in {err}");
    }
}

proptest! {
    #[test]
    fn character_limits_apply_to_unicode_scalar_counts(
        name_len in 1usize..70, description_len in 1usize..1060, compatibility_len in 1usize..515
    ) {
        let name = "木".repeat(name_len);
        let document = file(&name, &"é".repeat(description_len), &format!("compatibility: {}\n","本".repeat(compatibility_len)));
        prop_assert_eq!(Skill::parse(&name,&document).is_ok(),name_len <= 64 && description_len <= 1024 && compatibility_len <= 500);
    }
}

#[test]
fn explicit_root_reports_invalid_neighbors_and_keeps_valid_skills() {
    let temp = tempdir().expect("directory");
    let directory = temp.path().join("skills");
    let valid = install(&directory, "sample", &file("sample", "Valid", ""));
    let bad = install(&directory, "bad", &file("Wrong", "invalid", ""));
    fs::create_dir_all(directory.join("misc")).expect("ordinary directory");
    fs::write(directory.join("README.md"), "Overview").expect("ordinary file");

    let result = discover(&[Root {
        directory,
        boundary: temp.path().to_owned(),
    }]);
    assert_eq!(result.skills.len(), 1);
    assert_eq!(result.skills[0].path, valid);
    assert_eq!(result.problems.len(), 1);
    assert_eq!(result.problems[0].path, bad);
    assert!(matches!(result.problems[0].cause, Cause::Format(_)));
    // The message is only the path, and the cause is the source.
    let problem = &result.problems[0];
    assert_eq!(problem.to_string(), bad.display().to_string());
    assert!(problem.source().is_some_and(<dyn Error>::is::<Cause>));
    assert_eq!(
        ErrorChain::new(problem).to_string(),
        format!("{}: {}", bad.display(), ErrorChain::new(&problem.cause))
    );
}

#[cfg(unix)]
#[test]
fn link_aliases_are_deduplicated_and_links_outside_the_project_are_rejected() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().expect("tempdir");
    let project = temp.path().join("project");
    let native = project.join(".verona/skills");
    let compat = project.join(".agents/skills");
    fs::create_dir_all(&compat).expect("root");
    let valid = install(&native, "valid", &file("valid", "works", ""));
    let outside = install(
        &temp.path().join("private"),
        "outside",
        &file("outside", "external", ""),
    );
    symlink(valid.parent().expect("package"), compat.join("valid")).expect("alias");
    symlink(outside.parent().expect("package"), compat.join("outside")).expect("external link");
    let roots = [native, compat].map(|directory| Root {
        directory,
        boundary: project.clone(),
    });
    let result = discover(&roots);
    assert_eq!(result.skills.len(), 1);
    assert_eq!(result.skills[0].path, valid);
    assert_eq!(result.problems.len(), 1);
    assert!(matches!(result.problems[0].cause, Cause::Outside));
}
