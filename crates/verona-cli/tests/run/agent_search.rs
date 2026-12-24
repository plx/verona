//! A session offers the agent files from its working directory up to the
//! repository root, and `verona doctor` checks the same files (#1370).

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
    let output = f
        .command(&server.uri())
        .args(["Read the greeting.", "-C"])
        .arg(cwd)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests.last().unwrap().body_json().unwrap();
    let tools = body["tools"].as_array().unwrap();
    let spawn = tools.iter().find(|t| t["name"] == "child_spawn").unwrap();
    let description = spawn["description"].as_str().unwrap();
    let Some((_, agents)) = description.split_once("Available named agents include ") else {
        return Vec::new();
    };
    let agents = agents.strip_suffix('.').unwrap();
    agents.split(", ").map(str::to_owned).collect()
}

/// The files that `verona doctor` names in `cwd`, without the start of the path.
async fn checked(f: &Fixture, cwd: &Path) -> Vec<String> {
    let output = f
        .subcommand("http://127.0.0.1:9", "doctor")
        .args(["--json", "-C"])
        .arg(cwd)
        .output()
        .await
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let root = f.root.canonicalize().unwrap();
    let checks = report["checks"].as_array().unwrap().iter();
    checks
        .filter(|check| check["name"] == "layouts.agent")
        .map(|check| {
            let message = check["message"].as_str().unwrap();
            let (path, _) = message.split_once(" (skipped: ").unwrap();
            let path = Path::new(path).strip_prefix(&root).unwrap();
            path.display().to_string()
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
