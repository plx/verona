//! A session offers the agent files from its working directory up to the
//! repository root, with the subdirectories for Claude Code. `verona doctor`
//! checks the same files (#1370, #1372).

use super::*;
use std::path::Path;

/// The directories with agent files in the project `p`, and a name for each.
const PLACES: [(&str, &str); 3] = [("p", "root"), ("p/a", "middle"), ("p/a/b", "closest")];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Writes a Verona and a Claude agent that only this place has, and one of
/// each that does not load.
fn write_agents(dir: &Path, place: &str) {
    for kind in ["verona", "claude"] {
        let agents = dir.join(format!(".{kind}/agents"));
        // Only a Claude file declares its name.
        let name = if kind == "claude" {
            format!("name: claude-{place}\n")
        } else {
            String::new()
        };
        let text = format!("---\n{name}description: Help\n---\nHelp.");
        write(&agents.join(format!("{kind}-{place}.md")), &text);
        write(&agents.join("broken.md"), "---\nrole: child\n---\nHelp.");
    }
}

fn git(cwd: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=fixture", "-c", "user.email=fixture"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

/// The names of the agents that a session in `cwd` offers.
async fn offered(f: &Fixture, server: &MockServer, cwd: &Path) -> Vec<String> {
    started(f, server, cwd, &f.root.join("user")).await.0
}

/// The names of the agents that a session in `cwd` offers, and the fields of
/// each warning about an agent file.
async fn started(
    f: &Fixture,
    server: &MockServer,
    cwd: &Path,
    home: &Path,
) -> (Vec<String>, Vec<Value>) {
    let output = f
        .command(&server.uri())
        .env("HOME", home)
        .args(["Read the greeting.", "--log-format", "json", "-C"])
        .arg(cwd)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    let warnings = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["target"] == "verona::run::profiles")
        .map(|mut event| event["fields"].take())
        .collect();
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests.last().unwrap().body_json().unwrap();
    let tools = body["tools"].as_array().unwrap();
    let spawn = tools.iter().find(|t| t["name"] == "child_spawn").unwrap();
    let description = spawn["description"].as_str().unwrap();
    let Some((_, agents)) = description.split_once("Available named agents include ") else {
        return (Vec::new(), warnings);
    };
    let agents = agents.strip_suffix('.').unwrap();
    (agents.split(", ").map(str::to_owned).collect(), warnings)
}

/// The files that `verona doctor` names in `cwd`, without the start of the path.
async fn checked(f: &Fixture, cwd: &Path) -> Vec<String> {
    let checks = agent_checks(f, cwd, &f.root.join("user")).await;
    checks
        .into_iter()
        .map(|[status, message]| {
            assert_eq!(status, "warning");
            let (path, _) = message.split_once(" (skipped: ").unwrap();
            path.to_owned()
        })
        .collect()
}

/// The status and message of each check of agent files in `cwd`. The messages
/// leave out the path of the fixture.
async fn agent_checks(f: &Fixture, cwd: &Path, home: &Path) -> Vec<[String; 2]> {
    let output = f
        .subcommand("http://127.0.0.1:9", "doctor")
        .env("HOME", home)
        .args(["--json", "-C"])
        .arg(cwd)
        .output()
        .await
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    // The project's paths are canonical, and the user's are as given.
    let roots = [f.root.canonicalize().unwrap(), f.root.clone()];
    let checks = report["checks"].as_array().unwrap().iter();
    checks
        .filter(|check| check["name"] == "layouts.agent")
        .map(|check| {
            let message = check["message"].as_str().unwrap();
            let status = check["status"].as_str().unwrap();
            let message = roots.iter().fold(message.to_owned(), |text, root| {
                text.replace(&format!("{}/", root.display()), "")
            });
            [status.to_owned(), message]
        })
        .collect()
}

/// Starts in `cwd` and checks that the agents come from `places` alone, which
/// are in the project below `root` and have the closest first.
async fn check(f: &Fixture, server: &MockServer, cwd: &str, root: &str, places: &[&str]) {
    let mut expected = Vec::new();
    let mut broken = Vec::new();
    for kind in ["verona", "claude"] {
        for place in places {
            expected.push(format!("{kind}-{place}"));
            let (dir, _) = PLACES.iter().find(|(_, name)| name == place).unwrap();
            broken.push(format!("{root}{dir}/.{kind}/agents/broken.md"));
        }
    }
    expected.sort();
    let cwd = f.root.join(cwd);
    assert_eq!(offered(f, server, &cwd).await, expected, "{cwd:?}");
    assert_eq!(checked(f, &cwd).await, broken, "{cwd:?}");
}

#[tokio::test]
async fn agents_come_from_the_working_directory_up_to_the_repository_root() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    let f = Fixture::new();
    for (dir, place) in PLACES {
        write_agents(&f.root.join(dir), place);
    }
    // This directory is above the project.
    write_agents(&f.root, "above");

    // Without a repository, only the working directory counts.
    check(&f, &server, "p", "", &["root"]).await;
    check(&f, &server, "p/a", "", &["middle"]).await;

    let project = f.root.join("p");
    git(&project, &["init", "-q"]);
    // A directory below the working directory never counts.
    check(&f, &server, "p", "", &["root"]).await;
    check(&f, &server, "p/a", "", &["middle", "root"]).await;
    check(&f, &server, "p/a/b", "", &["closest", "middle", "root"]).await;

    // A linked worktree has a root of its own.
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "fixture"]);
    git(&project, &["worktree", "add", "-q", "../linked/p"]);
    check(&f, &server, "linked/p", "linked/", &["root"]).await;
    let places = ["closest", "middle", "root"];
    check(&f, &server, "linked/p/a/b", "linked/", &places).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_to_agents_elsewhere_in_the_repository_loads_from_a_subdirectory() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    let f = Fixture::new();
    let sub = f.root.join("p/sub");
    std::fs::create_dir_all(f.root.join("p/.git")).unwrap();
    std::fs::create_dir_all(sub.join(".claude")).unwrap();
    let tools = f.root.join("p/tools");
    write_agents(&tools, "tools");
    std::os::unix::fs::symlink(tools.join(".claude/agents"), sub.join(".claude/agents")).unwrap();
    assert_eq!(offered(&f, &server, &sub).await, ["claude-tools"]);
    assert_eq!(checked(&f, &sub).await, ["p/sub/.claude/agents/broken.md"]);
}

async fn model() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    server
}

/// An agent file for Claude Code with this name, and a field that Verona does
/// not use if `partial` is set.
fn claude_agent(path: &Path, name: &str, partial: bool) {
    let color = if partial { "color: red\n" } else { "" };
    let text = format!("---\nname: {name}\ndescription: Help\n{color}---\nHelp.");
    write(path, &text);
}

#[tokio::test]
async fn agents_for_claude_code_come_from_subdirectories_too() {
    let server = model().await;
    let f = Fixture::new();
    let project = f.root.join("p");
    let agents = project.join(".claude/agents");
    claude_agent(&agents.join("review/security.md"), "security", true);
    claude_agent(&agents.join("a/b/deep.md"), "deep", false);
    write(&agents.join("review/broken.md"), "Help.");
    let personal = f.root.join("user/.claude/agents");
    claude_agent(&personal.join("mine/own.md"), "own", false);
    // Verona documents only the directory itself for its own files.
    let native = project.join(".verona/agents/sub/native.md");
    write(&native, "---\ndescription: Help\n---\nHelp.");

    let home = f.root.join("user");
    let (names, warnings) = started(&f, &server, &project, &home).await;
    assert_eq!(names, ["deep", "own", "security"]);
    let fields: Vec<_> = warnings.iter().map(|w| &w["field"]).collect();
    assert_eq!(fields, ["Name", "Color"]);
    let expected = [
        "p/.claude/agents/review/broken.md (skipped: missing or invalid field name)",
        "p/.claude/agents/review/security.md (imported in part: Verona does not use the field color)",
    ]
    .map(|message| ["warning".to_owned(), message.to_owned()]);
    assert_eq!(agent_checks(&f, &project, &home).await, expected);
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_directory_of_agents_is_named_and_not_searched() {
    let server = model().await;
    let f = Fixture::new();
    let project = f.root.join("p");
    claude_agent(&f.root.join("elsewhere/a.md"), "elsewhere", false);
    let agents = project.join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::os::unix::fs::symlink(f.root.join("elsewhere"), agents.join("link")).unwrap();

    let home = f.root.join("user");
    let (names, warnings) = started(&f, &server, &project, &home).await;
    assert_eq!(names, [""; 0]);
    let expected = json!({
        "message": "skipping invalid Claude subagent; run `verona doctor` for details",
        "source": "Claude",
        "path": verona_types::secret::REDACTED,
        "field": "File",
        "failure": "NotSearched",
    });
    assert_eq!(warnings, [expected]);
    let expected = "p/.claude/agents/link (skipped: a linked directory is not searched)";
    assert_eq!(
        agent_checks(&f, &project, &home).await,
        [["warning", expected]]
    );
}

#[tokio::test]
async fn doctor_names_each_file_that_another_one_with_its_name_hides() {
    let server = model().await;
    let f = Fixture::new();
    let project = f.root.join("p");
    let agents = project.join(".claude/agents");
    // From the one that a session uses to the last one.
    let native = "---\ndescription: used\n---\nHelp.";
    write(&project.join(".verona/agents/review.md"), native);
    claude_agent(&agents.join("top.md"), "review", false);
    claude_agent(&agents.join("a/below.md"), "review", false);
    write(&f.root.join("home/config/agents/review.md"), native);
    // A file that does not load hides nothing.
    write(&agents.join("test.md"), "---\nname: test\n---\nHelp.");
    claude_agent(&agents.join("z/test.md"), "test", false);

    let home = f.root.join("user");
    let (names, warnings) = started(&f, &server, &project, &home).await;
    assert_eq!(names, ["review", "test"]);
    // Verona documents which file wins, so startup only warns of the bad one.
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let hidden = |path| {
        let message = format!("{path} (not used: p/.verona/agents/review.md has the same name)");
        ["ok".to_owned(), message]
    };
    let skipped = "p/.claude/agents/test.md (skipped: missing or invalid field description)";
    let expected = [
        ["warning".to_owned(), skipped.to_owned()],
        hidden("p/.claude/agents/top.md"),
        hidden("p/.claude/agents/a/below.md"),
        hidden("home/config/agents/review.md"),
    ];
    assert_eq!(agent_checks(&f, &project, &home).await, expected);
}

#[tokio::test]
async fn each_file_of_a_home_directory_that_is_the_project_counts_once() {
    let server = model().await;
    let f = Fixture::new();
    let home = f.root.join("p");
    let agents = home.join(".claude/agents");
    claude_agent(&agents.join("good.md"), "good", false);
    claude_agent(&agents.join("partial.md"), "partial", true);
    write(&agents.join("broken.md"), "Help.");
    let expected = [
        "p/.claude/agents/broken.md (skipped: missing or invalid field name)",
        "p/.claude/agents/partial.md (imported in part: Verona does not use the field color)",
    ]
    .map(|message| ["warning".to_owned(), message.to_owned()]);
    // In a repository, a session in a subdirectory finds them as well.
    std::fs::create_dir(home.join(".git")).unwrap();
    let below = home.join("work");
    std::fs::create_dir(&below).unwrap();
    for cwd in [&home, &below] {
        let (names, warnings) = started(&f, &server, cwd, &home).await;
        assert_eq!(names, ["good", "partial"]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(agent_checks(&f, cwd, &home).await, expected);
    }
}
