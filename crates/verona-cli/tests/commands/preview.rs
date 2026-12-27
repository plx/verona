//! Typed commands are an explicit, offline, policy-checked operation (#1595).

use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use tempfile::TempDir;

const LABEL: &str = "@workspace//review:command";
const VALUES: &str = r#"{"path":"src/retry.rs","depth":"quick"}"#;
const REVIEW: &str = r#"---
description: Review a source file for retry behavior.
parameters: ":inputs"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
manuals: [":advanced"]
tool_grants: [read]
role: reviewer
result_contract: ":findings"
---
Inspect {{ params.path }} at {{ params.depth }} depth.
Cite the lines supporting each finding."#;

struct Fixture {
    temp: TempDir,
    repo: PathBuf,
    package: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        let package = repo.join(".verona/packages/review");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("package.yaml"),
            r"
version: 1
resources:
  command: {kind: command, source: COMMAND.md, public: true}
  inputs: {kind: schema, source: inputs.json}
  findings: {kind: schema, source: findings.json}
  advanced: {kind: manual, source: MANUAL.md}
",
        )
        .unwrap();
        fs::write(package.join("COMMAND.md"), REVIEW).unwrap();
        fs::write(
            package.join("MANUAL.md"),
            "---\nname: advanced\ndescription: Read first.\n---\nPrivate {{ broken",
        )
        .unwrap();
        fs::write(
            package.join("inputs.json"),
            r#"{
            "type":"object", "additionalProperties":false, "required":["path","depth"],
            "properties":{"path":{"type":"string","minLength":1},
                          "depth":{"type":"string","enum":["quick","thorough"]}}
        }"#,
        )
        .unwrap();
        fs::write(
            package.join("findings.json"),
            r#"{
            "type":"object","additionalProperties":false,"required":["summary","lines"],
            "properties":{"summary":{"type":"string"},
                          "lines":{"type":"array","items":{"type":"integer","minimum":1}}}
        }"#,
        )
        .unwrap();
        Self {
            temp,
            repo,
            package,
        }
    }

    fn run(&self, placement: &str, params: &str, flags: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_verona"))
            .current_dir(&self.repo)
            .env("VERONA_HOME", self.temp.path().join("verona"))
            .env("HOME", self.temp.path().join("home"))
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .args([
                "commands",
                "preview",
                LABEL,
                "--packages",
                ".verona/packages",
                "--placement",
                placement,
                "--params",
                params,
            ])
            .args(flags)
            .output()
            .unwrap()
    }

    fn preview(&self, placement: &str, params: &str) -> Value {
        let output = self.run(placement, params, &["--json"]);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[test]
fn review_expands_once_and_tracks_metadata_without_loading_or_granting() {
    let fixture = Fixture::new();
    let report = fixture.preview("scope", VALUES);
    assert_eq!(report, fixture.preview("scope", VALUES));
    assert_eq!(report["label"], LABEL);
    assert_eq!(
        report["template"]["id"],
        "commands/workspace/review/command.md"
    );
    assert_eq!(report["caller"], "user");
    assert_eq!(report["placement"], "scope");
    assert_eq!(report["parameters"], "@workspace//review:inputs");
    assert_eq!(report["result_contract"], "@workspace//review:findings");
    assert_eq!(report["goal"], "Review retries in src/retry.rs");
    assert_eq!(
        report["prompt"],
        "Inspect src/retry.rs at quick depth.\nCite the lines supporting each finding."
    );
    assert_eq!(
        report["manuals"],
        json!([{"label":"@workspace//review:advanced"}])
    );
    assert_eq!(report["tool_grants"], json!(["read"]));
    assert_eq!(report["role"], "reviewer");
    assert!(!report.to_string().contains("Private"));
    let literal = fixture.preview(
        "scope",
        &VALUES.replace("src/retry.rs", "{{ params.depth }}"),
    );
    assert_eq!(literal["goal"], "Review retries in {{ params.depth }}");
    assert_eq!(literal["revision"], report["revision"]);
    fs::write(
        fixture.package.join("COMMAND.md"),
        REVIEW.replace("retry behavior", "errors"),
    )
    .unwrap();
    let changed = fixture.preview("scope", VALUES);
    assert_eq!(changed["prompt"], report["prompt"]);
    assert_ne!(changed["template"]["digest"], report["template"]["digest"]);
    assert_ne!(changed["revision"], report["revision"]);
    assert!(!fixture.temp.path().join("verona/data").exists());
}

#[test]
fn rejected_input_has_safe_structural_diagnostics_and_no_partial_output() {
    let fixture = Fixture::new();
    for (placement, params, code, rule) in [
        ("scope", r#"{"path":"PRIVATE"}"#, 1, "#/depth"),
        ("scope", r#"{"path":2,"depth":"PRIVATE"}"#, 1, "#/path"),
        (
            "scope",
            r#"{"path":"x","depth":"quick","PRIVATE":true}"#,
            1,
            "undeclared",
        ),
        ("scope", r#"{"path":"x","depth":"PRIVATE"}"#, 1, "#/depth"),
        (
            "scope",
            r#"{"path":"PRIVATE","path":"x","depth":"quick"}"#,
            2,
            "unique keys",
        ),
        ("scope", "{PRIVATE", 2, "unique keys"),
        ("prompt", VALUES, 1, "placement"),
        ("child", VALUES, 2, "placement"),
    ] {
        let output = fixture.run(placement, params, &[]);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert_eq!(output.stdout, b"");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(rule), "{stderr}");
        assert!(!stderr.contains("PRIVATE"), "{stderr}");
    }
}

#[test]
fn required_dependencies_and_project_read_denials_stop_preview() {
    let fixture = Fixture::new();
    let denied = fixture.run(
        "scope",
        VALUES,
        &[
            "-c",
            "permissions.rules=[{effect='deny',tool={name='read'}}]",
        ],
    );
    assert!(!denied.status.success(), "{denied:?}");
    assert_eq!(denied.stdout, b"");
    fs::write(
        fixture.package.join("COMMAND.md"),
        REVIEW.replace(
            r#"[":advanced"]"#,
            r#"[{manual: ":advanced", section: missing}]"#,
        ),
    )
    .unwrap();
    let missing = fixture.run("scope", VALUES, &[]);
    assert!(!missing.status.success(), "{missing:?}");
    assert_eq!(missing.stdout, b"");
    for reference in [":advanced", ":findings", ":inputs"] {
        fs::write(
            fixture.package.join("COMMAND.md"),
            REVIEW.replace(reference, ":missing"),
        )
        .unwrap();
        let missing = fixture.run("scope", VALUES, &[]);
        assert!(!missing.status.success(), "{missing:?}");
        assert_eq!(missing.stdout, b"");
    }
}

#[test]
fn preview_charges_one_complete_manual_per_label_even_when_the_files_are_shared() {
    let fixture = Fixture::new();
    let manifest = fixture.package.join("package.yaml");
    let mut declarations = fs::read_to_string(&manifest).unwrap();
    for label in ["two", "three", "four", "five"] {
        declarations.extend(["  ", label, ": {kind: manual, source: MANUAL.md}\n"]);
    }
    fs::write(manifest, declarations).unwrap();
    let bytes = usize::try_from(verona_types::ByteSize::from_mib(8).get()).unwrap();
    fs::write(fixture.package.join("MANUAL.md"), vec![b'x'; bytes]).unwrap();

    // Four labels reach 32 MiB. A repeated selection uses the cached manual.
    let command = fixture.package.join("COMMAND.md");
    let at_limit = REVIEW.replace(
        r#"[":advanced"]"#,
        r#"[":advanced",":two",":three",":four",":advanced"]"#,
    );
    fs::write(&command, &at_limit).unwrap();
    let accepted = fixture.run("scope", VALUES, &[]);
    assert!(accepted.status.success(), "{accepted:?}");

    fs::write(&command, at_limit.replacen(":advanced", ":five", 1)).unwrap();
    let rejected = fixture.run("scope", VALUES, &[]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(rejected.stdout.is_empty());
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("manual registration exceeds the package byte limit")
    );
}

#[test]
fn plain_expansion_has_no_scoped_requests_and_uses_its_prompt_as_goal() {
    let fixture = Fixture::new();
    fs::write(fixture.package.join("COMMAND.md"), "---\ndescription: Plain\nparameters: ':inputs'\ncaller: user\nplacement: prompt\n---\nSee {{ params.path }}").unwrap();
    let report = fixture.preview("prompt", VALUES);
    assert_eq!(report["prompt"], "See src/retry.rs");
    assert_eq!(report["goal"], report["prompt"]);
    assert!(report["result_contract"].is_null());
    assert!(report["role"].is_null());
    assert_eq!(report["manuals"], json!([]));
    assert_eq!(report["tool_grants"], json!([]));
}

#[cfg(unix)]
#[test]
fn preview_shows_hostile_arguments_safely_as_text_and_round_trips_json() {
    use super::hostile::{NAME, printed};
    let fixture = Fixture::new();
    let path = NAME.replace('\n', " ");
    let params = json!({"path":path,"depth":"quick"}).to_string();
    let output = fixture.run("scope", &params, &[]);
    assert!(output.status.success(), "{output:?}");
    let text = printed(output.stdout);
    assert!(text.contains(r"\u001B[2J\u009B2J\u202E"), "{text}");
    let output = fixture.run("scope", &params, &["--json"]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_str(&printed(output.stdout)).unwrap();
    assert_eq!(report["goal"], format!("Review retries in {path}"));
}

#[test]
fn embedding_uses_the_frozen_alias_and_checks_the_caller_before_input() {
    use verona_commands::command::typed::{
        CommandCaller::{Model, User},
        CommandPlacement::Scope,
        TypedCommandError,
    };
    use verona_config::{packages::Candidates, resources::ResourceAlias};
    use verona_core::prepare::{
        commands::{BoundCommand, PreviewError},
        packages::PackagePlan,
    };
    use verona_core::scheduler::SchedulerConfig;
    use verona_exec::env::Roots;
    use verona_tools::validate::SchemaCache;
    use verona_types::resource::ResourceKind;

    let fixture = Fixture::new();
    let root = verona_testkit::checkout::config_root(&fixture.repo);
    let alias = ResourceAlias {
        kind: ResourceKind::Command,
        name: "review".parse().unwrap(),
    };
    let plan = PackagePlan {
        workspace: Some((".verona/packages".parse().unwrap(), Candidates::Immediate)),
        aliases: vec![(alias.clone(), LABEL.parse().unwrap())],
        ..PackagePlan::default()
    };
    let frozen = plan
        .prepare(
            &SchedulerConfig::default(),
            &root,
            &Roots::new(&fixture.repo).unwrap(),
        )
        .unwrap()
        .freeze([])
        .unwrap();
    let label = frozen.prepared().bindings().lookup(&alias).unwrap();
    drop(fixture);
    let cache = SchemaCache::new();
    let command = BoundCommand::bind(&frozen, &cache, label.clone()).unwrap();
    assert!(matches!(
        command.preview(Model, Scope, json!({})),
        Err(PreviewError::Declaration(TypedCommandError::Caller))
    ));
    let params = json!({"path":"PRIVATE", "depth":"quick"});
    let expansion = command.preview(User, Scope, params.clone()).unwrap();
    assert_eq!(expansion.parameters(), &params);
    assert_eq!(expansion.goal(), "Review retries in PRIVATE");
    assert_eq!(expansion.command().definition().source(), REVIEW);
    assert!(!format!("{expansion:?}").contains("PRIVATE"));
    assert!(
        BoundCommand::bind(
            &frozen,
            &cache,
            "@workspace//review:inputs".parse().unwrap()
        )
        .is_err()
    );
}
