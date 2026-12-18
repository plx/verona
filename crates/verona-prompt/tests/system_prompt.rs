//! Snapshot tests for the assembled system prompt (#79).
//!
//! Each snapshot holds every block of the prompt for one model family,
//! headed by its kind, template id, and dependencies. To accept a change,
//! run the tests with `VERONA_UPDATE_SNAPSHOTS=1` and review the diff.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "VERONA_UPDATE_SNAPSHOTS rewrites the snapshots"
)]

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use verona_prompt::system::{
    EnvironmentFacts, GitFacts, GitState, ModelFamily, SystemPrompt, SystemPromptInput,
    ToolGuidance, assemble, system_registry,
};

fn input(family: &str) -> SystemPromptInput {
    SystemPromptInput {
        family: ModelFamily::new(family).expect("valid family"),
        scope_guidance: Some(
            "Use `scope_enter` to start a subtask with its own goal, and \
             `scope_exit` to fold it into a short result when it is done."
                .to_owned(),
        ),
        tools: vec![
            ToolGuidance {
                name: "shell".to_owned(),
                guidance: "Run a command in the working directory. Prefer the file tools \
                           for reading and editing files."
                    .to_owned(),
            },
            ToolGuidance {
                name: "edit".to_owned(),
                guidance: "Replace an exact string in a file you have read.".to_owned(),
            },
            ToolGuidance {
                name: "read".to_owned(),
                guidance: "Read a file, or a range of its lines.".to_owned(),
            },
        ],
        environment: EnvironmentFacts {
            working_directory: PathBuf::from("/home/dev/project"),
            platform: "linux".to_owned(),
            date: "2026-12-10".to_owned(),
            git: GitFacts::Repository(GitState {
                branch: Some("main".to_owned()),
                commit: Some("4f2a9c1".to_owned()),
                uncommitted_changes: false,
                diff_summary: None,
            }),
        },
    }
}

fn render_snapshot(prompt: &SystemPrompt) -> String {
    let mut out = String::new();
    for block in &prompt.blocks {
        let deps: Vec<&str> = block.dependencies.iter().map(|d| d.id.as_str()).collect();
        let kind = serde_json::to_value(block.kind).expect("kind serializes");
        let kind = kind.as_str().expect("kind is a string");
        let _ = writeln!(
            out,
            "=== {kind}: {} (uses: [{}]) ===",
            block.template.id,
            deps.join(", ")
        );
        out.push_str(&block.text);
    }
    out
}

fn check_snapshot(family: &str) {
    let registry = system_registry().expect("embedded templates parse");
    let prompt = assemble(&registry, &input(family)).expect("assemble");
    let actual = render_snapshot(&prompt);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("system_prompt_{family}.txt"));
    if std::env::var_os("VERONA_UPDATE_SNAPSHOTS").is_some() {
        fs::write(&path, &actual).expect("write snapshot");
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "reading {}: {err}; run with VERONA_UPDATE_SNAPSHOTS=1 to create it",
            path.display()
        )
    });
    assert!(
        actual == expected,
        "system prompt for {family} differs from {}; run with \
         VERONA_UPDATE_SNAPSHOTS=1 to update it\n--- actual ---\n{actual}",
        path.display()
    );
}

#[test]
fn snapshot_claude() {
    check_snapshot("claude");
}

#[test]
fn snapshot_gpt() {
    check_snapshot("gpt");
}

#[test]
fn rendering_is_stable_across_registries() {
    for family in ["claude", "gpt"] {
        let a = assemble(&system_registry().expect("registry"), &input(family)).expect("a");
        let b = assemble(&system_registry().expect("registry"), &input(family)).expect("b");
        assert_eq!(render_snapshot(&a), render_snapshot(&b));
        assert_eq!(a, b);
    }
}
