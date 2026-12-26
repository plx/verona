//! Claude command/agent compatibility tests (#238, #744, #1234, #1275, #1371).
//! `search.rs` covers which files discovery finds.

use proptest::prelude::*;
use std::{collections::BTreeSet, fs, path::Path};
use tempfile::tempdir;
use verona_commands::{
    agent::{AgentModel, ModelPin},
    claude::{ClaudeImportError, Sources, agent, command, discover_agents, discover_commands},
    command::CommandError,
    discover::Origin,
};
use verona_testkit::checkout::config_root;

const FIXTURE: &str = include_str!("fixtures/claude/commands/maintenance/describe.md");

fn tools(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

fn anthropic(model: &str) -> ModelPin {
    ModelPin {
        provider: "anthropic".into(),
        model: model.into(),
    }
}

#[test]
fn fixture_runs_as_a_versioned_verona_command() {
    let tmp = tempdir().unwrap();
    let project = tmp.path().join("repo");
    let commands = project.join(".claude/commands/maintenance");
    fs::create_dir_all(&commands).unwrap();
    fs::write(commands.join("describe.md"), FIXTURE).unwrap();
    fs::write(commands.join("bad.md"), "---\nargument-hint: {}\n---\nx").unwrap();
    let home = tmp.path().join("personal");
    fs::create_dir_all(home.join("commands")).unwrap();
    fs::write(home.join("commands/plain.md"), "\nPlain prompt").unwrap();
    let found = discover_commands(
        &config_root(&project),
        Some(&home),
        &Sources::default(),
        &|_, _| Ok(()),
    );
    assert_eq!(found.problems.len(), 1);
    assert_eq!(found.problems[0].path, commands.join("bad.md"));
    assert_eq!(found.definitions.len(), 2);
    let located = &found.definitions[0];
    assert_eq!(located.origin, Origin::Project);
    assert_eq!(located.command.name().as_str(), "maintenance:describe");
    assert_eq!(
        located.command.metadata().argument_hint.as_deref(),
        Some("[crate] [audience]")
    );
    let rendered = located
        .command
        .render_with_input(
            &["store".into(), "new users".into()],
            "store   \"new users\"",
        )
        .unwrap();
    assert!(rendered.goal.contains("Describe store for new users."));
    assert!(rendered.goal.contains("{{ crate.name }}"));
    assert!(rendered.goal.contains("Invocation: store   \"new users\""));
    assert_eq!(rendered.tool_grants, ["grep", "read", "view_image"]);
    assert_eq!(
        rendered.template.id.as_str(),
        "claude/commands/maintenance:describe.md"
    );
    assert_eq!(
        rendered.template.digest,
        verona_prompt::template::TemplateDigest::of(FIXTURE)
    );
    assert!(found.warnings.iter().all(|w| w.path == located.path));
    assert!(found.warnings.iter().any(|w| w.message == "color"));
    assert!(found.warnings.iter().any(|w| w.message.contains("Bash")));
    let plain = &found.definitions[1];
    assert_eq!(plain.origin, Origin::User);
    assert_eq!(plain.command.metadata().description, "Plain prompt");
    assert_eq!(
        plain.command.render(&["sample".into()]).unwrap().goal,
        "\nPlain prompt\n\nARGUMENTS: sample"
    );
}

#[test]
fn a_byte_order_mark_is_not_part_of_an_imported_body() {
    // Neither file has arguments, so its goal is its body.
    for source in [
        "\u{feff}Do it.",
        "\u{feff}---\ndescription: Act.\n---\nDo it.",
    ] {
        let imported = command(Path::new("do.md"), source, &Sources::default());
        assert_eq!(imported.unwrap().value.render(&[]).unwrap().goal, "Do it.");
    }
    let err = command(Path::new("do.md"), "\u{feff}\n", &Sources::default()).unwrap_err();
    assert!(
        matches!(err, ClaudeImportError::Format(CommandError::Empty("body"))),
        "{err}"
    );
}

#[test]
fn front_matter_that_never_closes_is_refused_not_read_as_the_body() {
    // As a body it would import the command and drop its restriction.
    let source = "---\ndisallowed-tools: Bash\nReview the diff.";
    let err = command(Path::new("review.md"), source, &Sources::default()).unwrap_err();
    assert!(
        matches!(
            err,
            ClaudeImportError::Format(CommandError::Delimiter("closing"))
        ),
        "{err}"
    );
}

#[test]
fn indexed_missing_named_and_escaped_placeholders() {
    let cmd = command(Path::new("show.md"), "---\narguments: first second\n---\n$0/$ARGUMENTS[0]/$first/$second/$2/\\$0/\\\\$0/\\$unknown", &Sources::default()).unwrap().value;
    assert_eq!(
        cmd.render(&["$first".into()]).unwrap().goal,
        "$first/$first/$first//$2/$0/\\\\$first/\\$unknown"
    );
    let cmd = command(Path::new("show.md"), "Only $12", &Sources::default())
        .unwrap()
        .value;
    assert_eq!(
        cmd.render(&["x".into()]).unwrap().goal,
        "Only $12\n\nARGUMENTS: x"
    );
}

#[test]
fn imports_agent_model_prompt_and_exact_tool_ceiling() {
    let mut sources = Sources {
        tools: tools(&["read", "shell", "write", "mcp__issues__get"]),
        ..Sources::default()
    };
    sources
        .models
        .insert("sonnet".into(), anthropic("fixture-model"));
    let source = "---\nname: investigator\ndescription: Understand the issue.\nmodel: sonnet\ndisallowedTools: Bash(git status:*), Write\ncolor: green\n---\nRead $ARGUMENTS literally.";
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join(".claude/agents");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("profile.md"), source).unwrap();
    let report = discover_agents(
        &config_root(tmp.path()),
        &[tmp.path().to_owned()],
        None,
        &sources,
        &|_, _| Ok(()),
    );
    assert!(report.problems.is_empty());
    let profile = &report.definitions[0].agent;
    assert_eq!(profile.name.as_str(), "investigator");
    assert_eq!(profile.prompt, "Read $ARGUMENTS literally.");
    assert_eq!(
        profile.metadata.model,
        Some(AgentModel::Pin(anthropic("fixture-model")))
    );
    assert_eq!(
        profile.metadata.tools,
        Some(tools(&["read", "mcp__issues__get"]))
    );
    assert_eq!(report.warnings[0].message, "color");
    assert_eq!(profile.reference.id.as_str(), "claude/agents/profile.md");
    assert_eq!(
        profile.reference.digest,
        verona_prompt::template::TemplateDigest::of(source)
    );
    let limited = source.replace("color: green", "tools: [Read, Edit, 'Bash(cargo test *)']");
    let imported = agent(Path::new("agent.md"), &limited, &sources).unwrap();
    assert_eq!(
        imported.value.metadata.tools,
        Some(tools(&[
            "read",
            "view_image",
            "edit",
            "multi_edit",
            "apply_patch"
        ]))
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|msg| msg.contains("qualified Bash"))
    );
    assert!(
        agent(
            Path::new("agent.md"),
            &source.replace("color: green", "isolation: worktree"),
            &sources
        )
        .unwrap_err()
        .to_string()
        .contains("isolation")
    );
    assert!(
        agent(
            Path::new("agent.md"),
            &source.replace("sonnet", "unresolved"),
            &sources
        )
        .is_err()
    );
}

#[test]
fn a_model_is_a_name_that_the_host_knows_then_inherit_or_a_full_id() {
    let import = |sources: &Sources, model: &str| {
        let source = format!("---\nname: a\ndescription: Test.\nmodel: {model}\n---\nWork.");
        agent(Path::new("a.md"), &source, sources).map(|found| found.value.metadata.model)
    };
    let pinned = |model: &str| Some(AgentModel::Pin(anthropic(model)));
    let none = Sources::default();
    assert_eq!(import(&none, "inherit").unwrap(), Some(AgentModel::Parent));
    assert_eq!(
        import(&none, "claude-fixture-1").unwrap(),
        pinned("claude-fixture-1")
    );
    let known = Sources {
        models: ["opus", "inherit", "claude-fixture-1"]
            .map(|name| (name.to_owned(), anthropic("chosen")))
            .into(),
        ..Sources::default()
    };
    for name in known.models.keys() {
        assert_eq!(import(&known, name).unwrap(), pinned("chosen"), "{name}");
    }
    // Claude Code documents its names in lowercase. `best` and `opusplan`
    // are names for a session and not for an agent.
    for name in ["sonnet", "Opus", "Inherit", "best", "opusplan", "other-1"] {
        let error = import(&known, name).unwrap_err();
        assert!(
            matches!(&error, ClaudeImportError::Model(refused) if refused == name),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn disallowed_edit_and_read_remove_every_verona_interface_for_them() {
    let sources = Sources {
        tools: tools(&[
            "apply_patch",
            "edit",
            "grep",
            "list",
            "multi_edit",
            "read",
            "shell",
            "view_image",
            "write",
        ]),
        ..Sources::default()
    };
    let allowed = |denied: &str| {
        let source = format!(
            "---\nname: limited\ndescription: Limited.\ndisallowedTools: {denied}\n---\nWork."
        );
        agent(Path::new("limited.md"), &source, &sources)
            .unwrap()
            .value
            .metadata
            .tools
            .unwrap()
    };
    assert_eq!(
        allowed("Edit"),
        tools(&["grep", "list", "read", "shell", "view_image", "write"])
    );
    assert_eq!(
        allowed("Read"),
        tools(&[
            "apply_patch",
            "edit",
            "grep",
            "list",
            "multi_edit",
            "shell",
            "write"
        ])
    );
    assert_eq!(allowed("Edit, Write"), allowed("Edit(src/**), Write"));
    assert!(!allowed("Edit, Write").contains("write"));
    // A command's allowed-tools holds permission rules, and an Edit rule also covers Write.
    let cmd = command(
        Path::new("fix.md"),
        "---\nallowed-tools: Edit\n---\nFix it.",
        &sources,
    )
    .unwrap();
    assert_eq!(
        cmd.value.metadata().tool_grants,
        ["apply_patch", "edit", "multi_edit", "write"]
    );
}

#[test]
fn a_deny_list_keeps_the_tools_of_the_engine_and_can_name_them() {
    let sources = Sources {
        tools: tools(&["edit", "read"]),
        engine_tools: tools(&["child_spawn", "load_skill", "tool_search"]),
        ..Sources::default()
    };
    let import = |limits: &str| {
        let source = format!("---\nname: limited\ndescription: Limited.\n{limits}\n---\nWork.");
        agent(Path::new("limited.md"), &source, &sources).map(|agent| agent.value)
    };
    for (limits, allowed) in [
        (
            "disallowedTools: Edit",
            &["child_spawn", "load_skill", "read", "tool_search"][..],
        ),
        (
            "disallowedTools: [Agent, tool_search]",
            &["edit", "load_skill", "read"],
        ),
        (
            "disallowedTools: load_skill",
            &["child_spawn", "edit", "read", "tool_search"],
        ),
        (
            "tools: Read\ndisallowedTools: load_skill",
            &["read", "view_image"],
        ),
    ] {
        let agent = import(limits).unwrap();
        assert_eq!(agent.metadata.tools, Some(tools(allowed)), "{limits}");
    }
    // A host that adds a tool to the list has to know what the file denies.
    let agent = import("tools: Read\ndisallowedTools: [Agent, tool_search]").unwrap();
    assert_eq!(agent.metadata.tools, Some(tools(&["read", "view_image"])));
    let denied = ["child_send", "child_spawn", "child_wait", "tool_search"];
    assert_eq!(agent.denied_tools, tools(&denied));
    assert_eq!(import("tools: Read").unwrap().denied_tools, tools(&[]));
    // `edit` alone would leave the other tools that Claude Code's `Edit` covers.
    for unclear in ["edit", "load_skills"] {
        let error = import(&format!("disallowedTools: {unclear}")).unwrap_err();
        assert!(error.to_string().contains(unclear), "{error}");
    }
}

#[test]
fn an_agent_can_list_or_deny_skill_and_tool_search() {
    let sources = Sources {
        tools: tools(&["grep"]),
        engine_tools: tools(&["call_tool", "load_skill", "tool_search"]),
        ..Sources::default()
    };
    let import = |limits: &str| {
        let source = format!("---\nname: limited\ndescription: Limited.\n{limits}\n---\nWork.");
        agent(Path::new("limited.md"), &source, &sources)
    };
    for (limits, allowed) in [
        (
            "tools: Grep, Skill, ToolSearch",
            &["grep", "load_skill", "tool_search"][..],
        ),
        (
            "disallowedTools: Skill",
            &["call_tool", "grep", "tool_search"],
        ),
        (
            "disallowedTools: [ToolSearch]",
            &["call_tool", "grep", "load_skill"],
        ),
        ("tools: Grep, Skill\ndisallowedTools: Skill", &["grep"]),
    ] {
        let imported = import(limits).expect(limits);
        let listed = imported.value.metadata.tools;
        assert_eq!(listed, Some(tools(allowed)), "{limits}");
        assert_eq!(imported.warnings, tools(&[]), "{limits}");
    }
    // The engine must not add a denied tool back.
    let denied = import("disallowedTools: Skill, ToolSearch").unwrap();
    let both = tools(&["load_skill", "tool_search"]);
    assert_eq!(denied.value.denied_tools, both);

    // A list of tools can't name one skill.
    for entry in ["Skill(deploy)", "Skill(deploy *)", "ToolSearch(deploy)"] {
        let error = import(&format!("disallowedTools: Grep, {entry}")).unwrap_err();
        assert!(
            matches!(&error, ClaudeImportError::DeniedTool(refused) if refused == entry),
            "{entry}: {error:?}"
        );
        let imported = import(&format!("tools: Grep, {entry}")).expect(entry);
        assert_eq!(imported.value.metadata.tools, Some(tools(&["grep"])));
        let name = entry.split('(').next().unwrap();
        let warning = format!("tools: skipped qualified {name} allowance");
        assert_eq!(imported.warnings, tools(&[&warning]));
    }

    // A command's list holds permission rules, which have no such names.
    let source = "---\nallowed-tools: Grep, Skill, ToolSearch\n---\nFix it.";
    let imported = command(Path::new("fix.md"), source, &sources).unwrap();
    assert_eq!(imported.value.metadata().tool_grants, ["grep"]);
    let unknown = ["Skill", "ToolSearch"].map(|name| format!("allowed-tools: unknown tool {name}"));
    assert_eq!(imported.warnings, unknown.into());
}

#[test]
fn a_field_that_could_be_a_misspelled_limit_rejects_the_agent() {
    let sources = Sources {
        tools: tools(&["read", "shell", "write"]),
        ..Sources::default()
    };
    for (written, meant) in [
        ("tool", "tools"),
        ("Tools", "tools"),
        ("tolls", "tools"),
        ("tols", "tools"),
        ("toosl", "tools"),
        ("toools", "tools"),
        ("allowed-tools", "tools"),
        ("allowedTools", "tools"),
        ("disallowedTool", "disallowedTools"),
        ("disallowed-tools", "disallowedTools"),
        ("disallowed_tools", "disallowedTools"),
        ("disalowedTools", "disallowedTools"),
        ("disallowedTolos", "disallowedTools"),
        ("disallowed-tolls", "disallowedTools"),
        ("deniedTools", "disallowedTools"),
        // One typo in the first letters still points at the right limit.
        ("dtools", "tools"),
        ("isallowedTools", "disallowedTools"),
        ("idsallowedTools", "disallowedTools"),
        ("pemissionMode", "permissionMode"),
        ("permission-mode", "permissionMode"),
        ("permissionMoed", "permissionMode"),
        ("isolaton", "isolation"),
        ("Isolation", "isolation"),
        ("hook", "hooks"),
        ("hokos", "hooks"),
        ("maxTurn", "maxTurns"),
        ("max_turns", "maxTurns"),
        ("mcpServer", "mcpServers"),
        ("mcpSevrers", "mcpServers"),
        ("skill", "skills"),
        ("skiills", "skills"),
    ] {
        // A correct limit in the same file does not make up for the other one.
        for correct in ["", "tools: [Read, Bash]\n"] {
            let source = format!(
                "---\nname: limited\ndescription: Limited.\n{correct}{written}: Read\n---\nWork."
            );
            let error = agent(Path::new("limited.md"), &source, &sources).expect_err(written);
            assert_eq!(
                error.to_string(),
                format!("unrecognized field {written} could be a misspelled {meant}")
            );
            let ClaudeImportError::Misspelled { field, limit } = error else {
                panic!("{written}: {error:?}");
            };
            assert_eq!((field.as_str(), limit), (written, meant));
        }
    }
}

#[test]
fn an_unrecognized_agent_field_that_is_not_a_limit_only_warns_and_is_named() {
    // Claude Code documents all but the last six, which are close to a limit
    // or to a name that it could add.
    for field in [
        "autoCompactWindow",
        "background",
        "color",
        "effort",
        "experimental",
        "initialPrompt",
        "memory",
        "omitClaudeMd",
        "colour",
        "disallowedModels",
        "rules",
        "tooth",
        "maxTokens",
        "permissions",
    ] {
        let source = format!("---\nname: open\ndescription: Open.\n{field}: fixture\n---\nWork.");
        let imported = agent(Path::new("open.md"), &source, &Sources::default()).expect(field);
        assert_eq!(imported.warnings, tools(&[field]));
        assert_eq!(imported.value.metadata.tools, None);
    }
}

#[test]
fn a_field_that_could_be_a_misspelled_limit_rejects_the_command() {
    for (written, meant) in [
        ("disalowed-tools", "disallowed-tools"),
        ("disallowed-tool", "disallowed-tools"),
        ("disallowed_tools", "disallowed-tools"),
        ("disallowedTools", "disallowed-tools"),
        ("Disallowed-Tools", "disallowed-tools"),
        ("disallowed-tolls", "disallowed-tools"),
        ("idsallowed-tools", "disallowed-tools"),
        ("denied-tools", "disallowed-tools"),
        ("contextt", "context"),
        ("Context", "context"),
        ("agnet", "agent"),
        ("agents", "agent"),
        ("hook", "hooks"),
        ("userInvocable", "user-invocable"),
        ("user-invocabel", "user-invocable"),
        ("path", "paths"),
    ] {
        // An allowance in the same file does not make up for the lost limit.
        for allowance in ["", "allowed-tools: Read\n"] {
            let source = format!("---\n{allowance}{written}: Write\n---\nWork.");
            let error =
                command(Path::new("limited.md"), &source, &Sources::default()).expect_err(written);
            assert_eq!(
                error.to_string(),
                format!("unrecognized field {written} could be a misspelled {meant}")
            );
            let ClaudeImportError::Misspelled { field, limit } = error else {
                panic!("{written}: {error:?}");
            };
            assert_eq!((field.as_str(), limit), (written, meant));
        }
    }
}

#[test]
fn an_unrecognized_command_field_that_is_not_a_limit_only_warns_and_is_named() {
    // Claude Code documents all but the last six. The first four of those can
    // only be a misspelled `allowed-tools`, or an agent's `tools`. Neither
    // limits a command.
    for field in [
        "name",
        "when_to_use",
        "disable-model-invocation",
        "model",
        "effort",
        "background",
        "shell",
        "metadata",
        "license",
        "compatibility",
        "allowed-tols",
        "allowed_tools",
        "allowedTools",
        "tools",
        "color",
        "invocable",
    ] {
        let source = format!("---\n{field}: fixture\n---\nWork.");
        let imported = command(Path::new("open.md"), &source, &Sources::default()).expect(field);
        assert_eq!(imported.warnings, tools(&[field]));
        assert_eq!(imported.value.metadata().tool_grants, [""; 0]);
    }
}

#[cfg(unix)]
#[test]
fn discovery_skips_linked_directories_and_rejects_an_escaping_file() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let commands = repo.join(".claude/commands");
    fs::create_dir_all(&commands).unwrap();
    fs::write(tmp.path().join("external.md"), "external").unwrap();
    symlink(&commands, commands.join("cycle")).unwrap();
    symlink(tmp.path().join("external.md"), commands.join("outside.md")).unwrap();
    fs::write(commands.join("good.md"), "good").unwrap();
    let found = discover_commands(&config_root(&repo), None, &Sources::default(), &|_, _| {
        Ok(())
    });
    assert_eq!(found.definitions.len(), 1);
    assert_eq!(found.problems.len(), 1);
    assert_eq!(found.problems[0].path, commands.join("outside.md"));
}

#[test]
fn unsupported_runtime_behavior_gets_path_diagnostics() {
    let sources = Sources::default();
    assert!(
        command(
            Path::new("cmd.md"),
            "---\ndisallowed-tools: Write\n---\nHi",
            &sources
        )
        .unwrap_err()
        .to_string()
        .contains("disallowed-tools")
    );
    assert!(
        command(Path::new("cmd.md"), "Look !\x60echo test\x60", &sources)
            .unwrap_err()
            .to_string()
            .contains("shell injection")
    );
    assert!(command(Path::new("../cmd.md"), "inline", &sources).is_err());
}

proptest! {
    #[test]
    fn supplied_values_are_substituted_once(value in "(.|\\n){0,180}") {
        let cmd = command(Path::new("cmd.md"), "x$0|$ARGUMENTS[0]|$ARGUMENTS", &Sources::default()).unwrap().value;
        let rendered = cmd.render(std::slice::from_ref(&value)).unwrap();
        prop_assert_eq!(rendered.goal, format!("x{value}|{value}|{value}"));
    }
}
