//! A frozen executable goes through the ordinary scheduler once (#1591).

use std::{collections::BTreeMap, ffi::OsString, fs};
use verona_config::{packages::Candidates, resources::ResourceAlias};
use verona_exec::process::{PipeLimits, PipeOutput, run_piped};
use verona_hooks::{Handler, HandlerError, Outcome, Point, Registry, Request};
use verona_permissions::rule::ArgPattern;
use verona_sandbox::Settings;
use verona_testkit::checkout::config_root;
use verona_tools::{
    exchange::Exchange,
    result::{EffectCertainty, ExecutionStatus},
    schema::SchemaSubset,
    tool::{FamilyDefault, NativeMode, NativeTool},
    validate::SchemaCache,
};
use verona_types::resource::{ResourceKind, ResourceLabel as PackageLabel};

use super::*;
use crate::prepare::{
    packages::{FrozenPackages, PackageImplementation, PackagePlan},
    tools::ToolBinding,
};
use crate::scheduler::packaged::{PackageLaunchError, PackagedTool, disposition};

const NAME: &str = "example__worker";
const HELPER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../verona-exec/tests/fixtures/packaged.sh"
);
const TIMEOUT: Duration = Duration::from_secs(10);

fn label() -> PackageLabel {
    "@example//demo:worker".parse().unwrap()
}

fn runtime() -> Blake3Digest {
    Blake3Digest::of(b"fixture-runtime")
}

fn frozen(platform: &str) -> FrozenPackages {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let demo = root.join("demo");
    fs::create_dir(&demo).unwrap();
    fs::write(
        demo.join("package.yaml"),
        "version: 1\nassets: [helper]\nresources:\n  worker: {kind: tool, public: true, source: tool.yaml}\n",
    ).unwrap();
    fs::write(
        demo.join("tool.yaml"),
        r"name: worker
description: Example worker.
input_schemas:
  default:
    type: object
    properties: {path: {type: string}}
    required: [path]
    additionalProperties: false
output_schemas: {default: {type: string}}
modes: {default: {input: default, output: default}}
",
    )
    .unwrap();
    fs::copy(HELPER, demo.join("helper")).unwrap();
    let alias = ResourceAlias {
        name: "worker".parse().unwrap(),
        kind: ResourceKind::Tool,
    };
    let prepared = PackagePlan {
        hosts: vec![(
            "example".parse().unwrap(),
            root.clone().try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: vec![(alias, label())],
        ..PackagePlan::default()
    }
    .prepare(
        &SchedulerConfig::default(),
        &config_root(&root),
        &Roots::new(&root).unwrap(),
    )
    .unwrap();
    // Lose the entire live package before binding, registering or launching.
    directory.close().unwrap();
    let implementation = PackageImplementation::Executable {
        file: "helper".parse().unwrap(),
        arguments: vec!["wire".to_owned()],
        platform: platform.parse().unwrap(),
        architecture: std::env::consts::ARCH.parse().unwrap(),
        runtime: runtime(),
    };
    prepared.freeze([(label(), implementation)]).unwrap()
}

#[tokio::test]
async fn missing_or_unsupported_bindings_fail_before_launch() {
    let packages = frozen(std::env::consts::OS);
    let unknown = "@example//absent:worker".parse().unwrap();
    assert!(matches!(
        PackagedTool::bind(&packages, &unknown, runtime(), None, TIMEOUT).await,
        Err(PackageLaunchError::Revision)
    ));
    let no_image = packages.prepared().freeze([]).unwrap();
    assert!(matches!(
        PackagedTool::bind(&no_image, &label(), runtime(), None, TIMEOUT).await,
        Err(PackageLaunchError::Executable)
    ));
    assert!(matches!(
        PackagedTool::bind(&frozen("unsupported"), &label(), runtime(), None, TIMEOUT).await,
        Err(PackageLaunchError::Platform)
    ));
    assert!(matches!(
        PackagedTool::bind(
            &packages,
            &label(),
            Blake3Digest::of(b"other"),
            None,
            TIMEOUT
        )
        .await,
        Err(PackageLaunchError::Runtime)
    ));
    assert!(matches!(
        PackagedTool::bind(&packages, &label(), runtime(), None, TIMEOUT).await,
        Err(PackageLaunchError::Isolation)
    ));
}

fn scheduled(packages: &FrozenPackages, tool: Arc<dyn NativeTool>, script: Script) -> AgentLoop {
    let mut tools = ToolRegistry::new();
    let binding = ToolBinding {
        alias: "worker".parse().unwrap(),
        origin: ToolOrigin::extension("example".parse().unwrap()),
        default: FamilyDefault::Register,
        views: &BTreeMap::new(),
    };
    packages
        .register_tool(&SchemaCache::new(), &mut tools, binding, tool)
        .unwrap();
    let (session, mut setup) = loop_fixture(script, Vec::new(), None, RequestPreamble::assemble);
    let mode = tools.get(NAME).unwrap().native_mode().unwrap();
    let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools);
    preamble.pin_packages(session.store(), packages).unwrap();
    setup.preamble = preamble
        .with_native_mode(mode, &SchemaSubset::full("fixture"))
        .unwrap();
    setup.tools = Arc::new(tools);
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Run the worker."))
        .unwrap();
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name(NAME)));
    agent
}

struct Rewrite;

fn payloads(agent: &AgentLoop) -> impl Iterator<Item = Payload> {
    use verona_model::apply::AnyEvent;

    agent
        .session
        .env()
        .journal
        .read_events(&agent.session.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .map(|row| {
            let AnyEvent::Known(event) = AnyEvent::from_raw(row).unwrap() else {
                panic!("unexpected unknown event")
            };
            event.data
        })
}

#[async_trait]
impl Handler for Rewrite {
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        let verona_hooks::Event::BeforeTool { call, .. } = &request.event else {
            return Ok(Outcome::Continue {});
        };
        let path = if call.id.as_str() == "refused" {
            "blocked"
        } else {
            "final"
        };
        Ok(Outcome::ModifyInput {
            input: serde_json::Map::from_iter([("path".to_owned(), json!(path))]),
        })
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
#[expect(
    clippy::disallowed_methods,
    reason = "VERONA_TEST_NONO names the sandbox worker for this opt-in test"
)]
async fn only_the_authorized_rewrite_reaches_the_frozen_helper() {
    let packages = frozen(std::env::consts::OS);
    let workspace = tempfile::tempdir().unwrap();
    let worker = std::env::var_os("VERONA_TEST_NONO").unwrap();
    let sandbox = Settings {
        enabled: true,
        worker: Some(worker.into()),
        ..Settings::default()
    }
    .configured(workspace.path())
    .unwrap();
    let callback = PackagedTool::bind(&packages, &label(), runtime(), sandbox.as_ref(), TIMEOUT)
        .await
        .unwrap();
    let callback = Arc::new(callback);
    // Even a byte-identical tool selected from a different directory
    // belongs to another capture. A mistaken host binding must not run it.
    let other = frozen(std::env::consts::OS);
    let stale = scheduled(&other, Arc::<PackagedTool>::clone(&callback), Script::new());
    let mode = stale.setup.tools.get(NAME).unwrap().native_mode().unwrap();
    let context = ToolContext::new(verona_tools::context::test_operation_id(1));
    let rejected = callback
        .call(mode, &context, json!({"path":"final"}))
        .await
        .unwrap();
    assert_eq!(
        rejected.observation().execution,
        Some((ExecutionStatus::Rejected, EffectCertainty::NotStarted))
    );
    let turn = Turn::new()
        .tool_call("refused", NAME, json!({"path":"original"}))
        .tool_call("approved", NAME, json!({"path":"original"}));
    let script = Script::new().turn(turn).turn(
        Turn::new()
            .expect(RequestMatcher::tool_result("approved"))
            .expect(RequestMatcher::contains_text("checked"))
            .text("done"),
    );
    let mut agent = scheduled(&packages, Arc::<PackagedTool>::clone(&callback), script);
    let mode = agent.setup.tools.get(NAME).unwrap().native_mode().unwrap();
    context.cancellation().cancel();
    let cancelled = callback
        .call(mode, &context, json!({"path":"final"}))
        .await
        .unwrap();
    assert_eq!(
        cancelled.observation().execution,
        Some((ExecutionStatus::Interrupted, EffectCertainty::NotStarted))
    );
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::deny(ToolSelector::name(NAME)).with_arg(ArgPattern::field("path", "blocked")),
    );
    let mut hooks = Registry::default();
    hooks
        .register(Point::BeforeTool, "rewrite", Arc::new(Rewrite))
        .unwrap();
    agent.install_hooks(hooks).await.unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let calls: Vec<_> = outcome
        .operations
        .iter()
        .copied()
        .filter(|&id| {
            let op = agent.session.state().operations.get(id).unwrap();
            let request: Value =
                crate::controls::read_object(agent.session(), op.request_ref).unwrap();
            request["name"] == NAME && request.get("authorization").is_some()
        })
        .collect();
    let [refused, approved] = calls.as_slice() else {
        panic!("unexpected calls {calls:?}")
    };
    let denied = recorded(&agent, *refused);
    assert_eq!(denied["native"]["status"], "rejected");
    assert_eq!(denied["native"]["effects"], "not_started");
    let started = payloads(&agent)
        .filter_map(|data| match data {
            Payload::OperationStarted(op) if calls.contains(&op.operation_id) => {
                Some(op.operation_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started, [*approved]);
    let result = recorded(&agent, *approved);
    assert_eq!(result["native"]["status"], "success");
    assert!(!result.to_string().contains("private diagnostics"));
}

// This trusted test callback needs a writable marker. The packaged profile
// tested above grants no such access. Use the same supervisor and terminal
// classification here, with an explicitly test-owned directory.
struct Marker(PathBuf);

#[async_trait]
impl NativeTool for Marker {
    async fn call(
        &self,
        mode: &NativeMode,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let exchange = Exchange::new(
            ctx.operation_id(),
            mode.mode(),
            mode.input(),
            mode.success(),
            None,
            &args,
        )
        .unwrap();
        let marker = self.0.join("started");
        let fixed = [
            OsString::from(HELPER),
            OsString::from("marker"),
            marker.clone().into_os_string(),
        ];
        let cancel = async {
            while !marker.try_exists().unwrap() || marker.metadata().unwrap().len() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let output = run_piped(
            Path::new("/bin/sh"),
            &fixed,
            &self.0,
            exchange.request(),
            PipeLimits {
                stdout: ByteSize::from_kib(4),
                stderr: ByteSize::from_kib(4),
                timeout: TIMEOUT,
            },
            cancel,
        )
        .await;
        Ok(disposition(exchange, output))
    }
}

#[test]
fn an_absolute_path_in_a_reply_remains_ordinary_string_data() {
    let packages = frozen(std::env::consts::OS);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    fs::write(&path, "private file contents").unwrap();
    let callback = Arc::new(Marker(directory.path().to_owned()));
    let agent = scheduled(&packages, callback, Script::new());
    let mode = agent.setup.tools.get(NAME).unwrap().native_mode().unwrap();
    let call = verona_tools::context::test_operation_id(1);
    let arguments = json!({"path":"input"});
    let exchange = Exchange::new(
        call,
        mode.mode(),
        mode.input(),
        mode.success(),
        None,
        &arguments,
    )
    .unwrap();
    let body = json!({"version":1, "call":call, "status":"ok", "value":path});
    let output = PipeOutput {
        exit: std::process::ExitStatus::default(),
        stdout: body.to_string().into_bytes(),
        stderr: b"private diagnostics".to_vec(),
    };
    let result = disposition(exchange, Ok(output));
    assert_eq!(result.structured, Some(json!(path)));
    assert!(!format!("{result:?}").contains("private file contents"));
    assert!(!format!("{result:?}").contains("private diagnostics"));
}

#[tokio::test]
async fn interruption_after_a_write_records_one_uncertain_terminal_result() {
    let packages = frozen(std::env::consts::OS);
    let directory = tempfile::tempdir().unwrap();
    let callback = Arc::new(Marker(directory.path().to_owned()));
    let turn = Turn::new().tool_call("write", NAME, json!({"path":"original"}));
    let mut agent = scheduled(&packages, callback, two_turns(turn, "write"));
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let [id] = outcome.operations.as_slice() else {
        panic!("unexpected extra operations")
    };
    let result = unknown_recorded(&agent, *id);
    assert_eq!(result["native"]["status"], "interrupted");
    assert_eq!(result["native"]["effects"], "unknown");
    let terminal = payloads(&agent)
        .filter(|data| match data {
            Payload::OperationCompleted(settled)
            | Payload::OperationFailed(settled)
            | Payload::OperationCancelled(settled) => settled.operation_id == *id,
            Payload::OperationOutcomeUnknown(unknown) => unknown.operation_id == *id,
            _ => false,
        })
        .count();
    assert_eq!(terminal, 1);
    let cold = Session::open(agent.session.env().clone(), agent.session.id()).unwrap();
    let resumed = AgentLoop::start(cold, agent.setup.clone()).unwrap();
    assert_eq!(
        resumed.session.state().operations.get(*id).unwrap().state,
        OperationState::Unknown
    );
    assert_eq!(unknown_recorded(&resumed, *id), result);
    let restored = resumed
        .setup
        .preamble
        .load_packages(resumed.session.store())
        .unwrap()
        .unwrap();
    assert_eq!(
        restored.revision(&label().package),
        packages.revision(&label().package)
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("started")).unwrap(),
        "started\n"
    );
}
