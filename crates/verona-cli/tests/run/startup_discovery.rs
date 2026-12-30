//! Skills, commands and agents pass the same read check as instructions (#1392).

use super::{Checkout, KEPT, PRIVATE, Value, first, provider, rule};

fn skill(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\nReference.")
}

fn command(description: &str) -> String {
    format!("---\ndescription: {description}\n---\n{description}")
}

const OFFLINE: &str = "http://127.0.0.1:1";

#[tokio::test]
async fn a_hidden_definition_neither_reaches_the_model_nor_hides_a_personal_one() {
    let c = Checkout::new();
    c.write("project/.git/HEAD", "ref: refs/heads/main\n");
    c.write("project/sub/example", "");
    c.link("project/sub", "linked");
    c.write(
        "project/.veronaignore",
        ".verona/skills/\n.claude/skills/\n**/agents/\n**/commands/\n",
    );
    for source in ["verona", "claude"] {
        let root = format!("project/.{source}");
        c.write(
            &format!("{root}/skills/{source}/SKILL.md"),
            &skill(source, PRIVATE),
        );
        c.write(&format!("{root}/commands/{source}.md"), &command(PRIVATE));
        let name = format!("hidden-{source}");
        let agent = if source == "claude" {
            skill(&name, PRIVATE)
        } else {
            command(PRIVATE)
        };
        c.write(&format!("{root}/agents/{name}.md"), &agent);
    }
    c.write(
        "verona/config/skills/verona/SKILL.md",
        &skill("verona", KEPT),
    );
    c.write("user/.claude/commands/claude.md", &command(KEPT));
    let server = provider().await;
    let invoke = c
        .command(OFFLINE, "commands")
        .args(["-C", "../linked", "invoke", "/verona"])
        .output()
        .await
        .unwrap();
    assert!(!invoke.status.success(), "{invoke:?}");
    let reason = String::from_utf8(invoke.stderr).unwrap();
    assert!(reason.contains("unknown command /verona"), "{reason}");
    assert!(reason.contains(".veronaignore"), "{reason}");
    assert!(!reason.contains(PRIVATE), "{reason}");
    let run = c
        .command(&server.uri(), "run")
        .args(["-C", "../linked", "--command", "verona"])
        .output()
        .await
        .unwrap();
    assert!(!run.status.success(), "{run:?}");
    assert!(server.received_requests().await.unwrap().is_empty());

    // The personal command still works through both paths.
    let invoke = c
        .command(OFFLINE, "commands")
        .args(["-C", "../linked", "invoke", "/claude"])
        .output()
        .await
        .unwrap();
    assert!(invoke.status.success(), "{invoke:?}");
    assert_eq!(String::from_utf8(invoke.stdout).unwrap().trim(), KEPT);
    let run = c
        .command(&server.uri(), "run")
        .args(["-C", "../linked", "--command", "claude"])
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let request = first(&server).await;
    assert!(
        request["system"]
            .to_string()
            .contains("verona: Kept rules."),
        "{request}"
    );
    assert!(request["messages"].to_string().contains(KEPT), "{request}");
    for text in [PRIVATE, "hidden-claude", "hidden-verona"] {
        assert!(!request.to_string().contains(text), "{request}");
    }
    let log = String::from_utf8(run.stderr).unwrap();
    assert!(!log.contains(".md"), "{log}");
    let output = c
        .command(OFFLINE, "doctor")
        .args(["-C", "../linked", "--json"])
        .output()
        .await
        .unwrap();
    let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
    let warnings: Vec<_> = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["status"] == "warning")
        .filter(|check| check["name"] == "layouts.skill" || check["name"] == "layouts.agent")
        .map(|check| check["message"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 4, "{doctor}");
    assert!(
        warnings
            .iter()
            .all(|message| message.contains(".veronaignore")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_link_must_pass_every_read_check_even_when_its_target_is_an_allowed_import() {
    let c = Checkout::new();
    c.write("project/manifest", &skill("example", PRIVATE));
    c.write("project/goal", &command(PRIVATE));
    let manifest = c.fixture.root.join("manifest");
    let goal = c.fixture.root.join("goal");
    let settings = format!(
        "instructions.external_imports = ['{}', '{}']\n",
        manifest.display(),
        goal.display()
    );
    let deny = rule("deny", "workspace", "denied/**");
    let ask = rule("ask", "workspace", "ask/**");
    c.write("verona/config/config.toml", &(settings + &deny + &ask));
    c.write("project/.veronaignore", "hidden/\n");
    c.write("project/bad/.veronaignore", "[z-a]\n");
    for (root, via) in [
        ("verona", ".ssh"),
        ("claude", "ask"),
        ("agents", "denied"),
        ("codex", "hidden"),
    ] {
        c.link(&manifest, &format!("project/{via}/skill"));
        c.link(
            c.fixture.root.join(via).join("skill"),
            &format!("project/.{root}/skills/example/SKILL.md"),
        );
    }
    for (name, via) in [
        ("protected", ".ssh"),
        ("ignored", "hidden"),
        ("asked", "ask"),
        ("refused", "denied"),
        ("unchecked", "bad"),
    ] {
        c.link(&goal, &format!("project/{via}/command"));
        let source = if name == "protected" {
            "verona"
        } else {
            "claude"
        };
        c.link(
            c.fixture.root.join(via).join("command"),
            &format!("project/.{source}/commands/{name}.md"),
        );
    }
    let (_, system) = c.run(&[]).await;
    assert!(!system.contains(PRIVATE), "{system}");
    let list = c
        .command(OFFLINE, "commands")
        .args(["list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    let commands: Vec<Value> = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0]["name"], "help");
    let reasons = String::from_utf8(list.stderr).unwrap();
    for text in [
        "protected pattern",
        "hides from the model",
        "ask/**",
        "denied/**",
        "cannot be read",
    ] {
        assert!(reasons.contains(text), "{reasons}");
    }
    assert!(!reasons.contains(PRIVATE), "{reasons}");
}

#[tokio::test]
async fn a_personal_source_in_or_linked_through_the_checkout_gets_no_exception() {
    for project in ["user", "user/repo", "project"] {
        let c = Checkout::at(project);
        c.write(&format!("{project}/.veronaignore"), "private/\n");
        let private = format!("{project}/private/skill");
        c.write(&private, &skill("example", PRIVATE));
        let personal = "user/.claude/skills/example/SKILL.md";
        if project == "project" {
            // The package is wholly inside the personal directory. The
            // intermediate link belongs to the checkout.
            c.write("user/body", &skill("example", PRIVATE));
            c.link(c.base.join("user/body"), "project/return");
            c.link(c.base.join("project/return"), personal);
        } else {
            c.link(c.base.join(private), personal);
        }
        let (_, system) = c.run(&[]).await;
        assert!(!system.contains(PRIVATE), "{project}: {system}");
    }
}
