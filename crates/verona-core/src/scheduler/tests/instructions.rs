//! A directory that a file tool reaches brings its instruction files into the
//! context, once (#797).

use verona_catalog::snapshot::from_models_dev_value;
use verona_config::{
    layer::{Layer as ConfigLayer, LayerData},
    load::Config,
    schema::Schema,
};
use verona_instructions::imports::{InstructionSettings, Precedence};
use verona_instructions::layouts::HarnessHomes;
use verona_instructions::{InstructionLoad, InstructionLoader, InstructionScope, SkippedFile};
use verona_model::apply::AnyEvent;
use verona_model::entry::Retention;
use verona_model::id::{IdGen, SystemIdGen};
use verona_permissions::rule::{ArgPattern, ExampleCall};
use verona_provider::adapter::AdapterInfo;
use verona_script::fixture::MemoryRuntime;
use verona_tools_patch::selection::{EditPolicy, EditStyle};

use super::*;
use crate::roles::RoleProviders;

/// A project whose tools are the real ones.
struct Checkout {
    /// The resolved project root, which is the workspace.
    root: PathBuf,
    loader: InstructionLoader,
    _dir: tempfile::TempDir,
}

impl Checkout {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let checkout = Self {
            loader: InstructionLoader::new(&root),
            root,
            _dir: dir,
        };
        for (path, text) in files {
            checkout.write(path, text);
        }
        checkout
    }

    /// The same files, for a session in `dir` below the project root.
    fn below(mut self, dir: &str) -> Self {
        self.root.push(dir);
        self.loader = InstructionLoader::new(&self.root);
        self
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn settings(mut self, settings: InstructionSettings) -> Self {
        self.loader = self.loader.with_settings(settings);
        self
    }

    fn setup(&self, provider: &Arc<ScriptedProvider>) -> LoopSetup {
        let tools = hidden::tools(&self.root, &PathVisibility::default());
        self.setup_with(provider, tools)
    }

    fn setup_with(&self, provider: &Arc<ScriptedProvider>, tools: Vec<Arc<dyn Tool>>) -> LoopSetup {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(ToolOrigin::Builtin, tool).unwrap();
        }
        let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry);
        preamble.set_editing(Some(EditPolicy {
            default: Some(EditStyle::Patch),
            ..EditPolicy::default()
        }));
        preamble.set_instructions(Arc::new(self.start_load(&SchedulerConfig::default())));
        let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(&self.root).unwrap());
        LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(provider),
            credentials: Credentials::None,
            preamble,
            tools: Arc::new(registry),
            environment: Some(EnvironmentHandle::new(environment)),
            config: LoopConfig::new(ModelConfig::new("scripted")),
        }
    }

    /// What a session with `config` starts with.
    fn start_load(&self, config: &SchedulerConfig) -> InstructionLoad {
        let roots = Roots::new(&self.root).unwrap();
        config.load_instructions(&self.loader, &roots).unwrap()
    }

    /// `agent` with the tools allowed and the loads turned on, and a prompt.
    fn ready(&self, mut agent: AgentLoop) -> AgentLoop {
        agent.scheduler.instructions = Some(self.loader.clone());
        let every_call = Rule::allow(ToolSelector::glob("*"));
        agent.scheduler.rules.push(Layer::User, every_call);
        agent
            .submit(&Item::text(Role::User, "Look around."))
            .unwrap();
        agent
    }

    /// A new session that follows `script`.
    fn start(&self, script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
        let provider = Arc::new(ScriptedProvider::new(script));
        let agent = AgentLoop::start(session(), self.setup(&provider)).unwrap();
        (self.ready(agent), provider)
    }

    /// The session of `agent`, read back from its journal. This checkout can
    /// be another one than before.
    fn resume(&self, agent: &AgentLoop, script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
        let provider = Arc::new(ScriptedProvider::new(script));
        let session = Session::open(agent.session.env().clone(), agent.session.id()).unwrap();
        let agent = AgentLoop::start(session, self.setup(&provider)).unwrap();
        (self.ready(agent), provider)
    }

    /// Runs one response with `calls`, and returns the request after it.
    async fn after(&self, calls: &[(&str, Value)]) -> (AgentLoop, CanonicalRequest) {
        let turn = calls
            .iter()
            .enumerate()
            .fold(Turn::new(), |turn, (at, (tool, arguments))| {
                turn.tool_call(format!("call-{at}"), *tool, arguments.clone())
            });
        let (mut agent, provider) = self.start(Script::new().turn(turn).turn(done()));
        assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        let request = provider.canonical_requests().pop().unwrap();
        (agent, request)
    }
}

fn session() -> Session {
    Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap()
}

#[cfg(unix)]
#[test]
fn discovery_refuses_a_link_that_changed_since_the_boundary_check() {
    use verona_config::boundary::{Located, PathBoundary};
    let checkout = Checkout::new(&[("one", "first"), ("two", "second")]);
    let root = &checkout.root;
    let link = root.join("guide");
    std::os::unix::fs::symlink("one", &link).unwrap();
    let boundary = PathBoundary::resolve(root).unwrap();
    let Located::Inside(target) = boundary.locate(&link).unwrap() else {
        panic!("the target is in the project");
    };
    let gate = SchedulerConfig::default()
        .discovery_gate(
            &verona_testkit::checkout::config_root(root),
            &Roots::new(root).unwrap(),
        )
        .unwrap();
    gate(&link, &target).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("two", &link).unwrap();
    let error = gate(&link, &target).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("changed during discovery"));
}

fn read(path: &str) -> (&'static str, Value) {
    ("read", json!({"path": path}))
}

/// One response for each of `paths` that reads it, and a last answer.
fn reads(paths: &[&str]) -> Script {
    let turns = paths.iter().map(|path| {
        // A session can follow one script after another.
        let id = format!("read-{}", SystemIdGen.next_uuid());
        Turn::new().tool_call(id, "read", json!({"path": path}))
    });
    turns.fold(Script::new(), Script::turn).turn(done())
}

fn done() -> Turn {
    Turn::new().text("Done.")
}

/// How often the conversation in `request` holds `text`.
fn count(request: &CanonicalRequest, text: &str) -> usize {
    let items = serde_json::to_string(&request.items).unwrap();
    items.matches(text).count()
}

/// Each instruction snapshot in the journal, with its source.
fn recorded_loads(agent: &AgentLoop) -> Vec<(String, InstructionLoad)> {
    let journal = &agent.session.env().journal;
    let rows = journal.read_events(&agent.session.id(), Seq::ZERO).unwrap();
    rows.into_iter()
        .filter_map(|row| match AnyEvent::from_raw(row).unwrap() {
            AnyEvent::Known(event) => match event.data {
                Payload::SnapshotRecorded(snapshot) => Some(snapshot),
                _ => None,
            },
            AnyEvent::Raw(_) => None,
        })
        .map(|snapshot| {
            let object = agent.session.store().get(snapshot.snapshot_ref.as_digest());
            let mut value: Value = serde_json::from_slice(&object.unwrap().bytes).unwrap();
            let tag = value.as_object_mut().unwrap().remove("verona_snapshot");
            assert_eq!(tag, Some(json!("instructions")));
            (snapshot.source, serde_json::from_value(value).unwrap())
        })
        .collect()
}

fn sources(agent: &AgentLoop) -> Vec<String> {
    let loads = recorded_loads(agent).into_iter();
    loads.map(|(source, _)| source).collect()
}

/// The last load in the journal.
fn last_load(agent: &AgentLoop) -> InstructionLoad {
    recorded_loads(agent).pop().unwrap().1
}

#[tokio::test]
async fn a_read_below_a_new_directory_adds_its_instructions_once_also_after_a_restart() {
    let checkout = Checkout::new(&[
        ("AGENTS.md", "Root rules."),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/inner/CLAUDE.md", "Inner rules."),
        ("sub/inner/file.rs", "fn main() {}"),
        ("sub/other.rs", "fn other() {}"),
        ("top.rs", "fn top() {}"),
    ]);
    let paths = [
        "top.rs",
        "sub/inner/file.rs",
        "sub/inner/file.rs",
        "sub/other.rs",
    ];
    let (mut agent, provider) = checkout.start(reads(&paths));
    agent.run().await.unwrap();
    let requests = provider.canonical_requests();
    let [first, top, inner, again, last] = requests.as_slice() else {
        panic!("five requests: {}", requests.len());
    };
    for request in [first, top] {
        assert_eq!(count(request, "Sub rules."), 0);
        assert_eq!(count(request, "Inner rules."), 0);
    }
    for request in [inner, again, last] {
        assert_eq!(count(request, "Sub rules."), 1);
        assert_eq!(count(request, "Inner rules."), 1);
        assert_eq!(count(request, "Root rules."), 0);
        assert_eq!(request.preamble, first.preamble);
    }
    // They follow the result of the call, the outermost first.
    let [.., result, rules] = inner.items.as_slice() else {
        panic!("a result and the instructions");
    };
    assert!(matches!(
        result.item.content.as_slice(),
        [verona_content::block::ContentBlock::ToolResult(_)]
    ));
    let text = serde_json::to_string(&rules.item).unwrap();
    assert!(text.contains("apply to work in `sub/inner`"), "{text}");
    assert!(
        text.find("Sub rules.") < text.find("Inner rules."),
        "{text}"
    );

    assert_eq!(sources(&agent), ["instructions", "instructions:sub/inner"]);
    let load = last_load(&agent);
    let files: Vec<_> = load.snapshot.files.iter().map(|file| &file.path).collect();
    let expected = ["sub/AGENTS.md", "sub/inner/CLAUDE.md"].map(|path| checkout.root.join(path));
    assert_eq!(files, expected.iter().collect::<Vec<_>>());

    // The entry can leave, and names the recorded load as its trigger.
    let state = agent.session.state();
    let entries = state.context.head().unwrap().entries();
    let retained: Vec<_> = entries
        .iter()
        .filter(|entry| matches!(entry.body, EntryBody::Capability { .. }))
        .map(|entry| entry.base.retention)
        .collect();
    let trigger_ref = state.snapshots["instructions:sub/inner"];
    assert_eq!(retained, [Retention::Rederivable { trigger_ref }]);

    let (mut agent, provider) = checkout.resume(&agent, reads(&["sub/inner/file.rs"]));
    agent.run().await.unwrap();
    for request in provider.canonical_requests() {
        assert_eq!(count(&request, "Sub rules."), 1);
        assert_eq!(count(&request, "Inner rules."), 1);
    }
    assert_eq!(sources(&agent).len(), 2);
}

/// A session can go on in another checkout of its project, where the same
/// files have other paths.
#[tokio::test]
async fn a_session_that_goes_on_in_another_checkout_knows_its_files() {
    let files = [
        ("AGENTS.md", "Root rules."),
        ("one/AGENTS.md", "Rules one."),
        ("one/file.rs", ""),
        ("two/AGENTS.md", "Rules two."),
        ("two/file.rs", ""),
    ];
    let (old, new) = (Checkout::new(&files), Checkout::new(&files));
    let (mut agent, _) = old.start(reads(&["one/file.rs"]));
    agent.run().await.unwrap();
    let (mut agent, provider) = new.resume(&agent, reads(&["one/file.rs", "two/file.rs"]));
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Root rules."), 0);
    assert_eq!(count(&last, "Rules one."), 1);
    assert_eq!(count(&last, "Rules two."), 1);
}

/// Which calls count, and by which path.
#[tokio::test]
async fn each_file_tool_reaches_the_paths_that_the_policy_allowed() {
    let checkout = Checkout::new(&[("real/file.rs", "marker\n"), ("other/file.rs", "marker\n")]);
    #[cfg(unix)]
    let named = {
        std::os::unix::fs::symlink("real", checkout.root.join("link")).unwrap();
        "link/file.rs"
    };
    #[cfg(not(unix))]
    let named = "real/file.rs";
    let real = checkout.root.join("real/file.rs");
    let (agent, _) = checkout.start(Script::new());
    let patch = format!(
        "*** Begin Patch\n*** Update File: {named}\n@@\n-marker\n+new\n\
         *** Add File: other/new.rs\n+new\n*** End Patch"
    );
    let patched = vec![checkout.root.join("other/new.rs"), real.clone()];
    for (tool, arguments, expected) in [
        ("read", json!({"path": named}), vec![real.clone()]),
        ("view_image", json!({"path": named}), vec![real.clone()]),
        ("write", json!({"path": named}), vec![real.clone()]),
        ("edit", json!({"path": named}), vec![real.clone()]),
        ("multi_edit", json!({"path": named}), vec![real.clone()]),
        ("grep", json!({"path": named}), vec![real.clone()]),
        (
            "list",
            json!({"path": "other"}),
            vec![checkout.root.join("other")],
        ),
        (
            "glob",
            json!({"pattern": "**"}),
            vec![checkout.root.clone()],
        ),
        ("apply_patch", json!({"patch": patch}), patched),
        ("lsp", json!({"path": named}), vec![]),
        ("lsp_diagnostics", json!({"path": named}), vec![]),
        ("shell", json!({"command": "pwd", "cwd": "real"}), vec![]),
    ] {
        let call = ToolCallBlock::new("call", tool, arguments);
        let paths = agent.tool_paths().unwrap().unwrap();
        let env = agent.shared_environment();
        let info = tool_info(&agent.setup.tools, tool, env);
        let checked = agent
            .checked_arguments(
                &info,
                &call,
                &Matcher::new(&RuleSet::new(), PathBases::default()).unwrap(),
                Some(&paths),
                env,
                PermissionMode::Default,
            )
            .await;
        assert_eq!(checked.denied, None, "{tool}");
        let mut reached = agent.reached_by(&info, checked.path.as_ref(), checked.access.as_ref());
        reached.sort();
        assert_eq!(reached, expected, "{tool}");
    }
}

#[tokio::test]
async fn one_response_loads_for_every_directory_that_its_successful_calls_reach() {
    let checkout = Checkout::new(&[
        ("a/AGENTS.md", "Rules for a."),
        ("a/file.rs", ""),
        ("b/AGENTS.md", "Rules for b."),
        ("c/AGENTS.md", "Rules for c."),
        ("d/AGENTS.md", "Rules for d."),
    ]);
    let patch = "*** Begin Patch\n*** Add File: b/new.rs\n+new\n*** End Patch";
    let (agent, request) = checkout
        .after(&[
            ("list", json!({"path": "c"})),
            ("apply_patch", json!({"patch": patch})),
            read("d/missing.rs"),
            read("a/file.rs"),
        ])
        .await;
    for (rules, expected) in [("a", 1), ("b", 1), ("c", 1), ("d", 0)] {
        let rules = format!("Rules for {rules}.");
        assert_eq!(count(&request, &rules), expected, "{rules}");
    }
    let expected = [
        "instructions",
        "instructions:a",
        "instructions:b",
        "instructions:c",
    ];
    assert_eq!(sources(&agent), expected);
}

/// The calls of a script count like those of the model.
#[tokio::test]
async fn a_call_that_a_script_makes_loads_instructions_too() {
    let checkout = Checkout::new(&[("AGENTS.md", "Root rules.")]);
    let turn = Turn::new().tool_call("script", "run_script", json!({"source": r#"["list"]"#}));
    let provider = Arc::new(ScriptedProvider::new(Script::new().turn(turn).turn(done())));
    // The fixture runtime gives each call an argument that `list` has not.
    let probe = Probe {
        name: "list",
        meta: ToolMeta::read_only().with_files(FileAccess::Walk),
        timeline: Arc::default(),
    };
    let setup = checkout
        .setup_with(&provider, vec![Arc::new(probe)])
        .with_scripts(MemoryRuntime, scripts::LIMITS)
        .unwrap();
    let mut agent = checkout.ready(AgentLoop::start(session(), setup).unwrap());
    checkout.write("CLAUDE.md", "Late rules.");
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Late rules."), 1);
    assert_eq!(count(&last, "Root rules."), 0);
    assert_eq!(sources(&agent), ["instructions", "instructions:."]);
}

/// The person's rules and ignore files hold for these files as they do for a
/// call of `read`, at every hop of a link, and for imports.
#[cfg(unix)]
#[tokio::test]
async fn a_file_that_read_may_not_show_without_asking_is_not_loaded() {
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    std::fs::create_dir(outside.join("listed")).unwrap();
    for name in ["listed/notes.md", "notes.md"] {
        std::fs::write(outside.join(name), "Outside rules.").unwrap();
    }
    let imports = "Kept rules. @../vault/hidden.md @../.env @../denied/a.md @../asked/a.md";
    let listed = outside.join("listed/notes.md");
    let imports = format!(
        "{imports} @{} @{}/notes.md",
        listed.display(),
        outside.display()
    );
    let checkout = Checkout::new(&[
        (".veronaignore", "vault/\nplain/AGENTS.md\n"),
        ("vault/hidden.md", "Secret rules."),
        ("vault/through", ""),
        (".env", "Secret rules."),
        ("denied/a.md", "Secret rules."),
        ("asked/a.md", "Secret rules."),
        ("open.md", "Secret rules."),
        ("plain/AGENTS.md", "Secret rules."),
        ("plain/file.rs", ""),
        ("target/file.rs", ""),
        ("route/file.rs", ""),
        ("away/file.rs", ""),
        ("imports/CLAUDE.md", &imports),
        ("imports/file.rs", ""),
    ])
    .settings(InstructionSettings {
        external_imports: vec![listed.try_into().unwrap()],
        ..InstructionSettings::default()
    });
    let link = |target: &Path, path: &str| {
        std::os::unix::fs::symlink(target, checkout.root.join(path)).unwrap();
    };
    link(Path::new("../vault/hidden.md"), "target/AGENTS.md");
    link(Path::new("../open.md"), "vault/on");
    link(Path::new("../vault/on"), "route/AGENTS.md");
    link(&outside.join("notes.md"), "away/AGENTS.md");

    let paths = ["plain", "target", "route", "away", "imports"].map(|dir| format!("{dir}/file.rs"));
    let (mut agent, provider) = checkout.start(reads(&paths.each_ref().map(String::as_str)));
    for (effect, glob) in [(Effect::Deny, "denied/**"), (Effect::Ask, "asked/**")] {
        let rule = Rule::new(effect, ToolSelector::name("read"));
        let rule = rule.with_arg(ArgPattern::workspace_path(glob));
        agent.scheduler.rules.push(Layer::User, rule);
    }
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);

    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Secret rules."), 0);
    assert_eq!(count(&last, "Kept rules."), 1);
    // The host lists one of the two files outside the project.
    assert_eq!(count(&last, "Outside rules."), 1);

    let skipped: Vec<_> = recorded_loads(&agent)
        .into_iter()
        .flat_map(|(_, load)| load.snapshot.skipped)
        .map(
            |SkippedFile {
                 path,
                 reason,
                 scope,
             }| {
                assert_eq!(scope, InstructionScope::Project);
                let path = path
                    .strip_prefix(&checkout.root)
                    .map_or(path.clone(), Path::to_path_buf);
                (path.display().to_string(), reason)
            },
        )
        .collect();
    let expected = [
        (
            "plain/AGENTS.md",
            "is hidden from the model by the ignore file",
        ),
        (
            "target/AGENTS.md",
            "leads, through a symbolic link, to a path",
        ),
        ("route/AGENTS.md", "follows symbolic links through a path"),
        (
            "away/AGENTS.md",
            "is outside the project: list it in `external_imports`",
        ),
        (
            "imports/../vault/hidden.md",
            "is hidden from the model by the ignore file",
        ),
        ("imports/../.env", "it matches protected pattern"),
        ("imports/../denied/a.md", "denied/**"),
        ("imports/../asked/a.md", "asked/**"),
        (
            outside.to_str().unwrap(),
            "external import requires host authorization",
        ),
    ];
    assert_eq!(skipped.len(), expected.len(), "{skipped:?}");
    for ((path, reason), (start, part)) in skipped.iter().zip(expected) {
        assert!(
            path.starts_with(start) && reason.contains(part),
            "{path}: {reason}"
        );
    }
}

/// A rule for work on untrusted evidence applies, because the result of the
/// call that led here is such evidence.
#[tokio::test]
async fn a_rule_for_untrusted_observations_holds_a_file_back() {
    let checkout = Checkout::new(&[
        ("AGENTS.md", "Root rules."),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/file.rs", ""),
    ]);
    let (mut agent, provider) = checkout.start(reads(&["sub/file.rs"]));
    let rule = Rule::ask(ToolSelector::name("read"))
        .with_arg(ArgPattern::workspace_path("**/AGENTS.md"))
        .when_untrusted();
    agent.scheduler.rules.push(Layer::User, rule);
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Sub rules."), 0);
    // There is none at the start.
    let start = checkout.start_load(&agent.scheduler).snapshot;
    assert!(start.text.contains("Root rules."), "{start:?}");
}

/// The files above the working directory belong to a session too. The rules and
/// the ignore files hold for them as they do in a session at the project root,
/// and those of the working directory still hold.
#[test]
fn a_start_below_the_project_root_reads_the_project_by_the_rules_of_both() {
    let checkout = Checkout::new(&[
        (".veronaignore", "/hidden.md\n"),
        ("hidden.md", "Secret rules."),
        ("denied/a.md", "Secret rules."),
        ("open.md", "Open rules."),
        (
            "CLAUDE.md",
            "Root rules. @hidden.md @denied/a.md @open.md @sub/denied/b.md",
        ),
        ("sub/denied/b.md", "Secret rules."),
        ("sub/AGENTS.md", "Sub rules."),
    ])
    .below("sub");
    let deny = Rule::deny(ToolSelector::name("read"));
    let deny = deny.with_arg(ArgPattern::workspace_path("denied/**"));
    let config = SchedulerConfig {
        rules: RuleSet::new().with(Layer::User, deny),
        ..SchedulerConfig::default()
    };
    let snapshot = checkout.start_load(&config).snapshot;
    for rules in ["Root rules.", "Open rules.", "Sub rules."] {
        assert!(snapshot.text.contains(rules), "{rules}: {snapshot:?}");
    }
    assert!(!snapshot.text.contains("Secret"), "{snapshot:?}");
    let project = checkout.root.parent().unwrap();
    let skipped: Vec<_> = snapshot.skipped.iter().map(|file| &file.path).collect();
    let expected = ["hidden.md", "denied/a.md", "sub/denied/b.md"].map(|path| project.join(path));
    assert_eq!(skipped, expected.iter().collect::<Vec<_>>());
}

/// An example in a rule is about the session's own directory. It stops no
/// session because it does not hold at the project root.
#[test]
fn a_rule_with_an_example_that_holds_only_below_the_project_root_stops_no_start() {
    let checkout = Checkout::new(&[
        ("denied/AGENTS.md", "Secret rules."),
        ("CLAUDE.md", "Root rules. @denied/AGENTS.md"),
        ("sub/AGENTS.md", "Sub rules."),
    ]);
    let above = checkout.root.join("denied/AGENTS.md");
    let checkout = checkout.below("sub");
    let mut deny = Rule::deny(ToolSelector::name("read"));
    deny = deny.with_arg(ArgPattern::workspace_path("denied/**"));
    deny.examples.not_matches.push(ExampleCall {
        tool: "read".into(),
        args: json!({"path": above}),
        command_arg: None,
        path_args: vec!["path".into()],
    });
    let config = SchedulerConfig {
        rules: RuleSet::new().with(Layer::User, deny),
        ..SchedulerConfig::default()
    };
    let snapshot = checkout.start_load(&config).snapshot;
    assert_eq!(snapshot.files.len(), 2, "{snapshot:?}");
    assert_eq!(snapshot.skipped.len(), 1, "{snapshot:?}");
}

/// The model can write a `CLAUDE.md` in its working directory and then reach
/// it. That must not show it what `read` may not.
#[tokio::test]
async fn a_later_load_imports_nothing_from_above_the_working_directory() {
    let checkout = Checkout::new(&[
        ("private.md", "Secret rules."),
        ("sub/near.md", "Near rules."),
        ("sub/new/CLAUDE.md", "@../../private.md @../near.md"),
        ("sub/new/file.rs", ""),
    ])
    .below("sub");
    let (_, request) = checkout.after(&[read("new/file.rs")]).await;
    assert_eq!(count(&request, "Near rules."), 1);
    assert_eq!(count(&request, "Secret rules."), 0);
}

/// The host names one file with an entry in `external_imports`, also one that
/// `read` may not show. If a link in the checkout is on the way, the checkout
/// says which file it is, so such an entry names nothing. The load reports it
/// (#1428).
#[cfg(unix)]
#[test]
fn an_external_import_loads_unless_a_link_of_the_checkout_leads_to_it() {
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    // Files with this ending are protected.
    let notes = outside.join("notes.key");
    std::fs::write(&notes, "Outside rules.").unwrap();
    let checkout = Checkout::new(&[("CLAUDE.md", "Root rules. @listed.md")]);
    let link = checkout.root.join("listed.md");
    std::os::unix::fs::symlink(&notes, &link).unwrap();
    // The home directory can be the project, or have links that lead there.
    let aside = outside.join("aside.md");
    std::os::unix::fs::symlink(&link, &aside).unwrap();
    for (entry, home, loads) in [
        (link, None, false),
        (aside, None, false),
        (notes, None, true),
        ("~/listed.md".into(), Some(&checkout.root), false),
        ("~/aside.md".into(), Some(&outside), false),
        ("~/notes.key".into(), Some(&outside), true),
    ] {
        let homes = home.map_or_default(HarnessHomes::under);
        let loader = checkout.loader.clone().with_harness_homes(homes);
        let loader = loader.with_settings(InstructionSettings {
            external_imports: vec![entry.clone().try_into().unwrap()],
            ..InstructionSettings::default()
        });
        let roots = Roots::new(&checkout.root).unwrap();
        let load = SchedulerConfig::default().load_instructions(&loader, &roots);
        let snapshot = load.unwrap().snapshot;
        assert!(snapshot.text.contains("Root rules."), "{snapshot:?}");
        assert_eq!(snapshot.text.contains("Outside rules."), loads, "{entry:?}");
        assert_eq!(snapshot.skipped.is_empty(), loads, "{snapshot:?}");
        let reports: Vec<_> = snapshot
            .skipped
            .iter()
            .filter(|file| file.scope == InstructionScope::User)
            .map(|file| (&file.path, file.reason.clone()))
            .collect();
        let reason = format!(
            "an entry of `external_imports`, in the [instructions] settings, allows nothing, \
             because `{}` is in the project and leads on through a symbolic link, which the \
             project can point at any file. List the file by a path that uses no link in the \
             project.",
            checkout.root.join("listed.md").display()
        );
        let expected = (!loads).then_some((&entry, reason));
        assert_eq!(reports, Vec::from_iter(expected), "{entry:?}");
    }
}

/// An entry whose way cannot be followed is reported once, with the reason of
/// the check that every path goes through.
#[cfg(unix)]
#[test]
fn an_external_import_whose_way_cannot_be_followed_is_reported() {
    let outside = tempfile::tempdir().unwrap();
    let looped = outside.path().join("loop.md");
    std::os::unix::fs::symlink("loop.md", &looped).unwrap();
    let below = outside.path().join("rules.md/below.md");
    std::fs::write(outside.path().join("rules.md"), "Outside rules.").unwrap();
    let entries = [looped, below];
    let checkout = Checkout::new(&[]).settings(InstructionSettings {
        external_imports: entries
            .iter()
            .map(|entry| entry.clone().try_into().unwrap())
            .collect(),
        ..InstructionSettings::default()
    });
    let skipped = checkout
        .start_load(&SchedulerConfig::default())
        .snapshot
        .skipped;
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    for ((file, entry), cause) in skipped.iter().zip(&entries).zip([
        "has too many levels of symbolic links",
        "Not a directory (os error 20)",
    ]) {
        assert_eq!(file.path, *entry);
        let start = "an entry of `external_imports`, in the [instructions] settings, allows \
                     nothing, because the way there cannot be followed: ";
        assert!(file.reason.starts_with(start), "{}", file.reason);
        assert!(file.reason.ends_with(cause), "{}", file.reason);
    }
}

/// An entry that leads through a link in the project does not allow the file to
/// anyone, so also not to an import in a file of the user.
#[cfg(unix)]
#[test]
fn an_external_import_through_a_link_of_the_checkout_allows_no_file_of_the_user_either() {
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    let notes = outside.join("notes.md");
    std::fs::write(&notes, "Outside rules.").unwrap();
    std::fs::create_dir_all(outside.join("home/.claude")).unwrap();
    let text = format!("User rules. @{}", notes.display());
    std::fs::write(outside.join("home/.claude/CLAUDE.md"), text).unwrap();
    for loads in [false, true] {
        let mut checkout = Checkout::new(&[]);
        let link = checkout.root.join("listed.md");
        std::os::unix::fs::symlink(&notes, &link).unwrap();
        let entry = if loads { notes.clone() } else { link };
        let homes = HarnessHomes::under(outside.join("home"));
        checkout.loader = checkout.loader.with_harness_homes(homes);
        let checkout = checkout.settings(InstructionSettings {
            external_imports: vec![entry.try_into().unwrap()],
            ..InstructionSettings::default()
        });
        let snapshot = checkout.start_load(&SchedulerConfig::default()).snapshot;
        assert!(snapshot.text.contains("User rules."), "{snapshot:?}");
        assert_eq!(
            snapshot.text.contains("Outside rules."),
            loads,
            "{snapshot:?}"
        );
    }
}

/// A later load says the same about a file that the start left out, so it adds
/// no second report.
#[cfg(unix)]
#[tokio::test]
async fn a_file_that_the_start_skipped_is_not_reported_again_later() {
    let outside = tempfile::NamedTempFile::new().unwrap();
    let checkout = Checkout::new(&[("sub/AGENTS.md", "Sub rules."), ("sub/file.rs", "")]);
    std::os::unix::fs::symlink(outside.path(), checkout.root.join("AGENTS.md")).unwrap();
    let (agent, request) = checkout.after(&[read("sub/file.rs")]).await;
    assert_eq!(count(&request, "Sub rules."), 1);
    let [start, later] = recorded_loads(&agent).try_into().expect("two loads");
    assert_eq!(start.1.snapshot.skipped.len(), 1);
    assert_eq!(later.1.snapshot.skipped, []);
}

/// A file that is skipped is recorded once, and nothing enters the context.
#[tokio::test]
async fn a_skipped_file_is_recorded_once() {
    let checkout = Checkout::new(&[
        (".veronaignore", "sub/AGENTS.md\n"),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/one/file.rs", ""),
        ("sub/two/file.rs", ""),
    ]);
    let (mut agent, provider) = checkout.start(reads(&["sub/one/file.rs", "sub/two/file.rs"]));
    agent.run().await.unwrap();
    assert_eq!(sources(&agent), ["instructions", "instructions:sub"]);
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "project-instructions"), 0);
}

/// The text does not come from a tool, but known credentials leave it all the
/// same before the journal and the model get it.
#[tokio::test]
async fn a_known_credential_is_taken_out_of_the_text() {
    let rules = "Sub rules. Use sk-known-credential here.";
    let checkout = Checkout::new(&[("sub/AGENTS.md", rules), ("sub/file.rs", "")]);
    let (mut agent, provider) = checkout.start(reads(&["sub/file.rs"]));
    let secret = Secret::new("sk-known-credential");
    assert!(agent.scheduler.secrets.add_credential(&secret));
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Sub rules. Use [REDACTED] here."), 1);
    let snapshot = last_load(&agent).snapshot;
    assert!(!snapshot.text.contains("sk-known"), "{}", snapshot.text);
    assert_eq!(snapshot.digest, snapshot.compute_digest());
}

/// The log says how many files a load left out or cut. The names and the
/// reasons are in the session.
#[tokio::test]
async fn a_skipped_or_cut_file_is_logged_without_its_name() {
    let mut checkout = Checkout::new(&[
        ("quiet/AGENTS.md", "Short rules."),
        ("quiet/file.rs", ""),
        (
            "vault/AGENTS.md",
            "Rules that are much longer than the cap allows.",
        ),
        ("vault/CLAUDE.md", "@missing.md"),
        ("vault/file.rs", ""),
    ]);
    checkout.loader = checkout.loader.with_cap_bytes(20);
    let start = || checkout.start(reads(&["quiet/file.rs", "vault/file.rs"])).0;
    // Other tests here log the same warning. `tracing` can miss a subscriber
    // that is set up while another thread logs an event for the first time, so
    // log this one before.
    start().run().await.unwrap();
    let mut agent = start();
    let target = "verona_core::scheduler::instructions";
    let check = crate::diagnostics::tests::observe("verona_core=warn", target, "WARN");
    agent.run().await.unwrap();
    let expected = json!({
        "message": "skipped or cut an instruction file for a directory reached later",
        "skipped": 1,
        "cut": 2,
    });
    check(
        &[expected],
        &["vault", "AGENTS.md", "missing.md", "Rules that"],
    );
    assert_eq!(last_load(&agent).snapshot.skipped.len(), 1);
}

/// The last call of a turn can remove the workspace. The answer to it still
/// goes to the model.
#[tokio::test]
async fn a_workspace_that_is_gone_is_logged_and_ends_no_turn() {
    let checkout = Checkout::new(&[("sub/AGENTS.md", "Sub rules."), ("sub/file.rs", "")]);
    let (mut agent, _) = checkout.start(Script::new());
    let target = "verona_core::scheduler::instructions";
    let check = crate::diagnostics::tests::observe("verona_core=warn", target, "WARN");
    let file = checkout.root.join("sub/file.rs");
    agent.reached.insert(file.clone());
    agent.scheduler.instructions = Some(InstructionLoader::new(checkout.root.join("gone")));
    agent.load_reached_instructions().await.unwrap();
    agent.reached.insert(file);
    std::fs::remove_dir_all(&checkout.root).unwrap();
    agent.load_reached_instructions().await.unwrap();
    let message = "could not look for instruction files in a directory reached later";
    let expected = json!({"message": message});
    check(&[expected.clone(), expected], &["gone", "sub"]);
    assert_eq!(sources(&agent), ["instructions"]);
}

#[tokio::test]
async fn a_path_outside_the_project_loads_nothing() {
    let other = Checkout::new(&[("AGENTS.md", "Other rules."), ("file.rs", "marker")]);
    let checkout = Checkout::new(&[("AGENTS.md", "Root rules.")]);
    let path = other.root.join("file.rs");
    let provider = Arc::new(ScriptedProvider::new(reads(&[path.to_str().unwrap()])));
    let mut setup = checkout.setup(&provider);
    let environment = LocalEnvironment::new(&checkout.root).unwrap();
    let environment: SharedEnvironment =
        Arc::new(environment.with_additional_root(&other.root).unwrap());
    setup.environment = Some(EnvironmentHandle::new(environment));
    let mut agent = checkout.ready(AgentLoop::start(session(), setup).unwrap());
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "marker"), 1);
    assert_eq!(count(&last, "Other rules."), 0);
    assert_eq!(sources(&agent), ["instructions"]);
}

#[tokio::test]
async fn a_file_over_the_cap_is_cut_and_recorded_as_cut() {
    let long = format!("Sub rules. {}", "x".repeat(200));
    let mut checkout = Checkout::new(&[("sub/AGENTS.md", &long), ("sub/file.rs", "")]);
    checkout.loader = checkout.loader.with_cap_bytes(100);
    let (agent, request) = checkout.after(&[read("sub/file.rs")]).await;
    assert_eq!(count(&request, "Sub rules."), 1);
    assert_eq!(count(&request, &"x".repeat(90)), 0);
    assert_eq!(count(&request, "truncated: included 100 of 211 bytes"), 1);
    let load = last_load(&agent);
    let [file] = load.snapshot.files.as_slice() else {
        panic!("one file");
    };
    assert!(file.truncated);
    assert_eq!((file.size, file.included_bytes), (211, 100));
    assert_eq!(load.snapshot.truncation.unwrap().omitted_bytes, 111);
    assert_eq!(load.snapshot.skipped, []);
}

#[tokio::test]
async fn precedence_orders_a_directory_that_holds_both_files() {
    for (precedence, first, last) in [
        (Precedence::ClaudeLast, "Agents rules.", "Claude rules."),
        (Precedence::AgentsLast, "Claude rules.", "Agents rules."),
    ] {
        let checkout = Checkout::new(&[
            ("sub/AGENTS.md", "Agents rules."),
            ("sub/CLAUDE.md", "Claude rules."),
            ("sub/file.rs", ""),
        ])
        .settings(InstructionSettings {
            precedence,
            ..InstructionSettings::default()
        });
        let (_, request) = checkout.after(&[read("sub/file.rs")]).await;
        let text = serde_json::to_string(&request.items).unwrap();
        let (first, last) = (text.find(first).unwrap(), text.find(last).unwrap());
        assert!(first < last, "{precedence:?}: {text}");
    }
}

/// Without the record of its start, nothing says which files a session has.
#[tokio::test]
async fn a_session_that_did_not_record_its_start_loads_nothing_later() {
    let checkout = Checkout::new(&[
        ("AGENTS.md", "Root rules."),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/file.rs", ""),
    ]);
    let provider = Arc::new(ScriptedProvider::new(reads(&["sub/file.rs"])));
    let mut setup = checkout.setup(&provider);
    setup.preamble.instructions = None;
    let mut agent = checkout.ready(AgentLoop::start(session(), setup).unwrap());
    agent.run().await.unwrap();
    let last = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&last, "Sub rules."), 0);
    assert_eq!(sources(&agent), [""; 0]);
}

/// A home directory whose name is not UTF-8 does not keep a session from
/// starting. Without a record it loads nothing later.
#[cfg(unix)]
#[test]
fn a_start_that_cannot_be_recorded_is_left_out() {
    use std::os::unix::ffi::OsStrExt;

    let checkout = Checkout::new(&[("AGENTS.md", "Root rules.")]);
    let mut load = checkout.start_load(&SchedulerConfig::default());
    load.names
        .push(std::ffi::OsStr::from_bytes(b"/home/\xff").into());
    let provider = Arc::new(ScriptedProvider::new(Script::new()));
    let mut setup = checkout.setup(&provider);
    setup.preamble.instructions = Some(Arc::new(load));
    let target = "verona_core::scheduler::instructions";
    let check = crate::diagnostics::tests::observe("verona_core=warn", target, "WARN");
    let agent = AgentLoop::start(session(), setup).unwrap();
    let message = "could not record the instruction files; none will load for other directories";
    check(&[json!({"message": message})], &["/home"]);
    assert_eq!(sources(&agent), [""; 0]);
}

/// An agent whose main model takes `input` tokens. A long answer or a long
/// file makes its next request too large.
fn limited(checkout: &Checkout, script: Script, input: u64) -> (AgentLoop, Arc<ScriptedProvider>) {
    let limits = |input: u64| json!({"tool_call": true, "limit": {"context": 240_000, "input": input, "output": 4096}});
    let models = json!({"main": limits(input), "compact": limits(200_000)});
    let catalog = from_models_dev_value(json!({"local": {"models": models}}), None).unwrap();
    let settings = "[roles.main]\n[roles.compaction]\n\
         [providers.priority]\nglobal = ['local']\n\
         [providers.local.roles]\nmain = {model = 'main'}\ncompaction = {model = 'compact'}\n";
    let settings = LayerData::from_toml(ConfigLayer::User, "user.toml", settings).unwrap();
    let config = Config::from_layers(Schema::builtin(), vec![settings]).unwrap();
    let script = script.adapter_info(AdapterInfo::new("local", "test"));
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut setup = checkout.setup(&provider);
    setup.config = LoopConfig::new(ModelConfig::new("main"));
    let roles = RoleProviders::new(catalog);
    let agent = AgentLoop::start_with_providers(session(), setup, Some(&config), roles).unwrap();
    (checkout.ready(agent), provider)
}

/// A compaction leaves the files behind. The next call there loads them
/// again, as they are by then.
#[tokio::test]
async fn a_compaction_drops_the_files_and_the_next_call_loads_them_again() {
    let checkout = Checkout::new(&[
        ("AGENTS.md", "Root rules."),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/file.rs", ""),
    ]);
    let read = || Turn::new().tool_call("read", "read", json!({"path": "sub/file.rs"}));
    let script = Script::new()
        .turn(read())
        .turn(Turn::new().text("test results ".repeat(40_000)))
        .turn(Turn::new().text("Historical checks complete."))
        .turn(Turn::new().tool_call("again", "read", json!({"path": "sub/file.rs"})))
        .turn(done());
    let (mut agent, provider) = limited(&checkout, script, 40_000);
    Box::pin(agent.run()).await.unwrap();
    let loaded = provider.canonical_requests().pop().unwrap();
    assert_eq!(count(&loaded, "Sub rules."), 1);
    checkout.write("sub/AGENTS.md", "New sub rules.");
    agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
    Box::pin(agent.run()).await.unwrap();
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let [.., summary, after, again] = requests.as_slice() else {
        panic!("a summary, and two requests after it");
    };
    assert_eq!(count(summary, "Sub rules."), 1);
    assert_eq!(count(after, "sub rules."), 0);
    assert_eq!(count(after, "Sub rules."), 0);
    assert_eq!(count(again, "Sub rules."), 0);
    assert_eq!(count(again, "New sub rules."), 1);
    assert_eq!(count(again, "Root rules."), 0);
    let expected = ["instructions", "instructions:sub", "instructions:sub"];
    assert_eq!(sources(&agent), expected);
}

/// A session that asks nobody about its scopes.
fn scoped_session() -> Session {
    use verona_model::control::{ApprovalMode, ControlChange, DecisionKind};

    let mut session = session();
    let accept = ControlChange::ApprovalMode {
        decision: DecisionKind::LifecycleProposal,
        mode: ApprovalMode::AcceptAll,
    };
    let accept = Payload::ControlChanged(accept);
    let accept = EventDraft::new(session.next_id(), ActorRef::User, accept);
    session.commit(vec![accept]).unwrap();
    session
}

/// A rewind to a position before the files came in leaves them behind.
#[tokio::test]
async fn a_rewind_drops_the_files_and_the_next_call_loads_them_again() {
    let checkout = Checkout::new(&[("sub/AGENTS.md", "Sub rules."), ("sub/file.rs", "")]);
    let read = |id: &str| Turn::new().tool_call(id, "read", json!({"path": "sub/file.rs"}));
    let rewind = |id: &str, cut: Value| Turn::new().tool_call(id, "scope_rewind", cut);
    let script = Script::new()
        .turn(read("before"))
        .turn(rewind("offers", json!({})));
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut setup = checkout.setup(&provider).with_scope_tools().unwrap();
    setup.config.max_iterations = std::num::NonZeroUsize::new(2).unwrap();
    let mut agent = checkout.ready(AgentLoop::start(scoped_session(), setup).unwrap());
    let run = agent.run().await.unwrap();
    let offers = agent.session.state().operations.get(run.operations[1]);
    let offers = offers.unwrap().result_ref.unwrap();
    let offers: Value = crate::controls::read_object(&agent.session, offers).unwrap();
    let offers = offers["structured"]["scope_cut_offers"].as_array().unwrap();
    let start = "Start of the current user request";
    let start = offers.iter().find(|offer| offer["label"] == start).unwrap();
    for turn in [
        rewind("rewind", json!({"cut": start["handle"]})),
        read("after"),
        done(),
    ] {
        provider.push(turn);
    }
    while agent.run().await.unwrap().stop != LoopStop::EndTurn {}
    let requests = provider.canonical_requests();
    let counts: Vec<_> = requests.iter().map(|r| count(r, "Sub rules.")).collect();
    assert_eq!(counts, [0, 1, 1, 0, 1]);
}

/// The files leave with the scope that a call loaded them in, also for a
/// session that is read back.
#[tokio::test]
async fn the_files_leave_with_their_scope_and_the_next_call_loads_them_again() {
    let checkout = Checkout::new(&[("sub/AGENTS.md", "Sub rules."), ("sub/file.rs", "")]);
    let read = |id: &str| Turn::new().tool_call(id, "read", json!({"path": "sub/file.rs"}));
    let finish = json!({"narrative": "Looked at it."});
    let script = Script::new()
        .turn(Turn::new().tool_call("enter", "scope_enter", json!({"goal": "Look at sub."})))
        .turn(read("inside"))
        .turn(Turn::new().tool_call("finish", "scope_finish", finish))
        .turn(done())
        .turn(read("outside"))
        .turn(done());
    let provider = Arc::new(ScriptedProvider::new(script));
    let setup = || checkout.setup(&provider).with_scope_tools().unwrap();
    let mut agent = checkout.ready(AgentLoop::start(scoped_session(), setup()).unwrap());
    agent.run().await.unwrap();
    let session = Session::open(agent.session.env().clone(), agent.session.id()).unwrap();
    let mut agent = checkout.ready(AgentLoop::start(session, setup()).unwrap());
    agent.run().await.unwrap();
    let requests = provider.canonical_requests();
    let counts: Vec<_> = requests.iter().map(|r| count(r, "Sub rules.")).collect();
    assert_eq!(counts, [0, 0, 1, 0, 0, 1]);
}

/// The text counts in the size of the next request. A file that does not fit
/// makes the session compact first, as any other content does.
#[tokio::test]
async fn the_text_counts_in_the_size_of_the_request() {
    for (rules, compacts) in [(20, false), (4000, true)] {
        let rules = "Sub rules. ".repeat(rules);
        let checkout = Checkout::new(&[("sub/AGENTS.md", &rules), ("sub/file.rs", "")]);
        let read = Turn::new().tool_call("read", "read", json!({"path": "sub/file.rs"}));
        let mut script = Script::new().turn(read);
        if compacts {
            script = script.turn(Turn::new().text("Read one file."));
        }
        let mut checkout = checkout;
        checkout.loader = checkout.loader.with_cap_bytes(100_000);
        let (mut agent, provider) = limited(&checkout, script.turn(done()), 16_000);
        Box::pin(agent.run()).await.unwrap();
        provider.assert_finished();
        let last = provider.canonical_requests().pop().unwrap();
        assert_eq!(count(&last, "Sub rules.") == 0, compacts);
    }
}
