//! Differential acceptance corpus for the Agent Skills reference validator (#208).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the corpus runs the reference validator that VERONA_SKILLS_REF names"
)]

use std::{fs, path::Path, process::Command};
use tempfile::tempdir;
use verona_skills::skill::Skill;

struct Case {
    name: String,
    manifest: String,
    valid: bool,
}

fn case(name: &str, manifest: impl Into<String>, valid: bool) -> Case {
    Case {
        name: name.into(),
        manifest: manifest.into(),
        valid,
    }
}

fn manifest(name: &str, description: &str, optional: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n{optional}---\n")
}

fn corpus() -> Vec<Case> {
    let mut cases = vec![
        case(
            "review-notes",
            include_str!("fixtures/review-notes/SKILL.md"),
            true,
        ),
        case(
            "bad-layout",
            include_str!("fixtures/bad-layout/SKILL.md"),
            false,
        ),
        case(
            "minimal",
            manifest("minimal", "Use this fixture to review a draft.", ""),
            true,
        ),
        case(
            "レビュー",
            manifest("レビュー", "Compare the original and edited text.", ""),
            true,
        ),
        case(
            "café",
            manifest("cafe\u{301}", "Compare a normalized name.", ""),
            true,
        ),
        case(
            "platform",
            manifest(
                "platform",
                "Build locally.",
                "compatibility: Requires Git.\nallowed-tools: read grep\n",
            ),
            true,
        ),
        case(
            "empty-body",
            "---\r\nname: empty-body\r\ndescription: Build a release\r\n---\r\n",
            true,
        ),
        case(
            "missing-name",
            "---\ndescription: no name here\n---\n",
            false,
        ),
        case(
            "missing-description",
            "---\nname: missing-description\n---\n",
            false,
        ),
        case(
            "missing-delimiters",
            "name: missing-delimiters\ndescription: invalid\n",
            false,
        ),
        case(
            "unclosed",
            "---\nname: unclosed\ndescription: invalid\n",
            false,
        ),
        case(
            "unknown",
            manifest("unknown", "Unknown property.", "invented: value\n"),
            false,
        ),
        case(
            "duplicate",
            manifest("duplicate", "Repeated property.", "description: other\n"),
            false,
        ),
        case(
            "mismatch",
            manifest("other", "Directory mismatch.", ""),
            false,
        ),
        case(
            "underscore",
            manifest("under_score", "Invalid character.", ""),
            false,
        ),
        case("-edge", manifest("-edge", "Leading hyphen.", ""), false),
        case("edge-", manifest("edge-", "Trailing hyphen.", ""), false),
        case("Upper", manifest("Upper", "Uppercase.", ""), false),
        case("blank", manifest("blank", "'   '", ""), false),
    ];
    cases.extend(length_cases());
    cases
}

fn length_cases() -> Vec<Case> {
    let max_name = "a".repeat(64);
    let over_name = "x".repeat(65);
    vec![
        case(
            &max_name,
            manifest(&max_name, "At the name limit.", ""),
            true,
        ),
        case(
            &over_name,
            manifest(&over_name, "Over the name limit.", ""),
            false,
        ),
        case(
            "limits",
            manifest(
                "limits",
                &"本".repeat(1024),
                &format!("compatibility: {}\n", "é".repeat(500)),
            ),
            true,
        ),
        case(
            "description-limit",
            manifest("description-limit", &"本".repeat(1025), ""),
            false,
        ),
        case(
            "compat-limit",
            manifest(
                "compat-limit",
                "Over the compatibility limit.",
                &format!("compatibility: {}\n", "é".repeat(501)),
            ),
            false,
        ),
    ]
}

#[test]
fn classifies_the_offline_corpus() {
    for case in corpus() {
        assert_eq!(
            Skill::parse(&case.name, &case.manifest).is_ok(),
            case.valid,
            "{}",
            case.name
        );
    }
}

#[test]
#[ignore = "run just skill-conformance to install the pinned reference validator"]
fn matches_pinned_reference() {
    let executable = std::env::var_os("VERONA_SKILLS_REF").expect("run just skill-conformance");
    let temp = tempdir().expect("fixture directory");
    let mut mismatches = Vec::new();
    for case in corpus() {
        let directory = temp.path().join(&case.name);
        fs::create_dir(&directory).expect("create skill package");
        fs::write(directory.join("SKILL.md"), &case.manifest).expect("write fixture");
        let reference = reference_accepts(Path::new(&executable), &directory);
        let local = Skill::parse(&case.name, &case.manifest);
        if reference != local.is_ok() || reference != case.valid {
            mismatches.push(format!(
                "{}: expected {}, skills-ref {reference}, Verona {:?}",
                case.name,
                case.valid,
                local.map(|_| "accepted")
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn reference_accepts(executable: &Path, directory: &Path) -> bool {
    let result = Command::new(executable)
        .arg("validate")
        .arg(directory)
        .output()
        .expect("run skills-ref");
    let stderr = String::from_utf8_lossy(&result.stderr);
    match result.status.code() {
        Some(0) => true,
        Some(1) if stderr.contains("Validation failed for ") => false,
        status => panic!(
            "reference validator failed to run for {} ({status:?}): {stderr}",
            directory.display()
        ),
    }
}
