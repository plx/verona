//! Scoped disclosure through a typed command and real operation receipts (#1597).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use verona_commands::command::typed::{CommandCaller::User, CommandPlacement::Scope};
use verona_config::resources::ResourceAlias;
use verona_context::spill::{SpillLimits, SpillPolicy};
use verona_core::{
    api::ApiError,
    prepare::{
        commands::{BoundCommand, CommandPreview},
        packages::{FrozenPackages, PackageImplementation},
        tools::ToolBinding,
        views::{ResultView, ViewStatus},
    },
    scheduler::{SchedulerConfig, packaged::PackagedTool},
    session::SessionEnv,
};
use verona_exec::env::Roots;
use verona_model::{
    capability, id::OperationId, operation::OperationState, outcome::ContractResult,
};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_provider::adapter::LoweredRequest;
use verona_testkit::{checkout::config_root, scripted::Matcher};
use verona_tools::{
    meta::ToolMeta,
    tool::{FamilyDefault, NativeMode, NativeTool},
    validate::SchemaCache,
};
use verona_tools_fs::{read::ReadTool, state::FileStateTracker};
use verona_types::{
    BaselineTokens, Blake3Digest, ByteSize,
    resource::{ResourceKind, ResourceLabel},
};

use super::*;

const SOURCE: &str = include_str!("../../../verona-testkit/tests/scoped-resources/source.txt");
const FILE: &str = "src/retry.rs";
const REPORT: &str = "review__report";
const DEFINITION: &str = "Match any literal within one line";
const SECTION: &str = "Overlapping windows merge.";
const ROOT: &str = "Each call chooses its own input.";

#[derive(Clone, Copy, Debug)]
struct Review {
    deferred: bool,
    section: bool,
}

/// Count entry to each real implementation separately from persisted results.
struct Counted {
    calls: Arc<AtomicUsize>,
    tool: Arc<dyn NativeTool>,
}

impl Counted {
    fn wrap(tool: Arc<dyn NativeTool>, calls: &Arc<AtomicUsize>) -> Arc<dyn NativeTool> {
        Arc::new(Self {
            tool,
            calls: Arc::clone(calls),
        })
    }
}

#[async_trait]
impl NativeTool for Counted {
    fn meta(&self) -> ToolMeta {
        self.tool.meta()
    }

    async fn call(
        &self,
        mode: &NativeMode,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.tool.call(mode, ctx, args).await
    }
}

pub(super) fn review_fixture() -> Fixture {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("src")).unwrap();
    fs::write(fixture.root.join(FILE), SOURCE).unwrap();
    fixture
}

fn register_reader(
    tools: &mut ToolRegistry,
    frozen: &FrozenPackages,
    reads: &Arc<AtomicUsize>,
) -> SchedulerConfig {
    let reader = Arc::new(ReadTool::new(Arc::new(FileStateTracker::new())));
    let views = reader::register(
        tools,
        Arc::clone(&reader),
        Counted::wrap(reader, reads),
        frozen,
    );
    SchedulerConfig {
        views: Arc::new(views),
        ..SchedulerConfig::default()
    }
}

/// Build the same reader for the child-profile comparison.
pub(super) fn with_deferred_reader(
    fixture: &Fixture,
    provider: ScriptedProvider,
    calls: &Arc<AtomicUsize>,
) -> EngineBuilder {
    let (frozen, _) = Review {
        deferred: true,
        section: true,
    }
    .packages(fixture, false);
    let mut tools = ToolRegistry::new();
    let scheduler = register_reader(&mut tools, &frozen, calls);
    fixture
        .builder_with_resources(provider, tools, true, &[], None, Some(&frozen))
        .permissions(scheduler)
}

fn report() -> ResourceLabel {
    "@workspace//review:report".parse().unwrap()
}

fn runtime() -> Blake3Digest {
    Blake3Digest::of(b"headless-review-fixture")
}

fn review_command(packages: &FrozenPackages) -> BoundCommand {
    BoundCommand::bind(
        packages,
        &SchemaCache::new(),
        "@workspace//review:command".parse().unwrap(),
    )
    .unwrap()
}

fn copy_files(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

impl Review {
    fn packages(self, fixture: &Fixture, helper: bool) -> (FrozenPackages, CommandPreview) {
        let root = fixture.root.canonicalize().unwrap();
        let command = root.join("packages/review");
        copy_files(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../verona-testkit/tests/scoped-resources/review"),
            &command,
        );
        let mut plan = reader::plan();
        // Change one declaration per axis. Everything else, including the
        // source and the two compiled success contracts, stays identical.
        if !self.deferred {
            let installed = root.join("installed");
            let local = installed.join("read");
            copy_files(&plan.hosts[0].1.as_path().join("read"), &local);
            let declaration = local.join("tool.yaml");
            let text = fs::read_to_string(&declaration).unwrap();
            fs::write(
                declaration,
                text.replace("exposure: deferred", "exposure: inline"),
            )
            .unwrap();
            plan.hosts[0].1 = installed.try_into().unwrap();
        }
        if !self.section {
            let path = command.join("COMMAND.md");
            let source = fs::read_to_string(&path).unwrap();
            fs::write(
                path,
                source.replace("manuals: []", r#"manuals: ["@builtin//read:manual"]"#),
            )
            .unwrap();
        }
        plan.aliases.push((
            ResourceAlias {
                kind: ResourceKind::Manual,
                name: "reader".parse().unwrap(),
            },
            "@builtin//read:manual".parse().unwrap(),
        ));
        plan.workspace = Some((
            "packages".parse().unwrap(),
            verona_config::packages::Candidates::Immediate,
        ));
        let mut selected = vec![reader::implementation()];
        if helper {
            plan.aliases.push((
                ResourceAlias {
                    kind: ResourceKind::Tool,
                    name: "report".parse().unwrap(),
                },
                report(),
            ));
            selected.push((
                report(),
                PackageImplementation::Executable {
                    file: "report.sh".parse().unwrap(),
                    arguments: Vec::new(),
                    platform: std::env::consts::OS.parse().unwrap(),
                    architecture: std::env::consts::ARCH.parse().unwrap(),
                    runtime: runtime(),
                },
            ));
        }
        let packages = plan
            .prepare(
                &SchedulerConfig::default(),
                &config_root(&root),
                &Roots::new(&root).unwrap(),
            )
            .unwrap()
            .freeze(selected)
            .unwrap();
        let bound = review_command(&packages);
        let preview = bound.preview(User, Scope, json!({"path":FILE})).unwrap();
        // A changed declaration cannot replace a checked preview in this epoch.
        fs::write(command.join("COMMAND.md"), "Replacement on disk.").unwrap();
        (packages, preview)
    }

    fn script(self, helper: bool) -> Script {
        let mut script = Script::new()
            .turn(Turn::new().tool_call("default", "read", json!({"path":FILE,"limit":1})))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("fn send()"))
                    .text("Ready."),
            );
        for n in 1..=2 {
            if self.section {
                script = script.turn(Turn::new().tool_call(
                    format!("manual-{n}"),
                    "load_skill",
                    json!({"manual":"reader","section":"windows"}),
                ));
            }
            if self.deferred {
                script = script.turn(Turn::new().tool_call(
                    format!("search-{n}"),
                    "tool_search",
                    json!({"query":"read.matches"}),
                ));
            }
            let call = format!("matches-{n}");
            script = script.turn(
                Turn::new()
                    .expect(Matcher::contains_text("Review retries in src/retry.rs"))
                    .expect(Matcher::contains_text(SECTION))
                    .tool_call(
                        call.clone(),
                        "read_matches",
                        json!({
                            "path":FILE,"patterns":["retry","limit"],"before":1,"after":1
                        }),
                    ),
            );
            let mut finish = Turn::new()
                .expect(Matcher::contains_text("Lines 2–6 (hits 3, 5)"))
                .expect(Matcher::contains_text("Lines 9–10 (hits 10)"));
            if helper {
                script = script.turn(finish.tool_call(
                    format!("report-{n}"),
                    REPORT,
                    json!({"lines":[3,5,10]}),
                ));
                finish = Turn::new().expect(Matcher::contains_text("3 matching lines"));
            }
            script = script.turn(finish.tool_call(
                format!("repair-{n}"),
                "scope_finish",
                json!({"structured":{"evidence":call,"lines":"three"}}),
            ));
            finish = Turn::new().expect(Matcher::contains_text("#/lines"));
            script = script
                .turn(finish.tool_call(
                    format!("finish-{n}"),
                    "scope_finish",
                    json!({"structured":{"evidence":call,"lines":[3,5,10]}}),
                ))
                .turn(Turn::new().text("Review saved."));
        }
        script
    }

    fn ordinary(self, initial: &[LoweredRequest], shared_search: bool) {
        assert_eq!(initial.len(), 2);
        for request in initial {
            let bytes = std::str::from_utf8(&request.body).unwrap();
            assert_eq!(bytes.contains(DEFINITION), !self.deferred);
            assert!(!bytes.contains(SECTION) && !bytes.contains(ROOT));
            assert!(!bytes.contains("source_stable"));
        }
        let initial_body: Value = serde_json::from_slice(&initial[0].body).unwrap();
        let offered: Vec<_> = initial_body["preamble"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["spec"]["name"].as_str().unwrap(),
                    serde_json::to_vec(t).unwrap().len(),
                )
            })
            .collect();
        for name in ["tool_search", "call_tool"] {
            assert_eq!(
                offered.iter().any(|(tool, _)| *tool == name),
                self.deferred || shared_search
            );
        }
        assert_eq!(
            offered.iter().any(|(tool, _)| *tool == "read_matches"),
            !self.deferred
        );
        let relevant: Vec<_> = offered
            .iter()
            .filter(|(name, _)| matches!(*name, "tool_search" | "call_tool" | "read_matches"))
            .collect();
        println!("discovery {relevant:?}");
    }

    fn scope(self, advanced: &[LoweredRequest], n: usize, helper: bool) {
        let loads = usize::from(self.section) + usize::from(self.deferred);
        assert_eq!(advanced.len(), loads + 4 + usize::from(helper));
        for (index, request) in advanced.iter().enumerate().take(loads + 1) {
            let sent = std::str::from_utf8(&request.body).unwrap();
            assert_eq!(sent.contains(ROOT), !self.section);
            assert_eq!(sent.contains(SECTION), !self.section || index > 0);
            assert_eq!(sent.contains(DEFINITION), !self.deferred || index == loads);
            assert!(!sent.contains("Replacement on disk."));
        }
        let folded = std::str::from_utf8(&advanced.last().unwrap().body).unwrap();
        assert!(!folded.contains(SECTION) && !folded.contains(ROOT));
        assert_eq!(folded.contains(DEFINITION), !self.deferred);
        assert!(folded.contains(&format!("matches-{n}")));
        assert!(!folded.contains("retry </window> & reconnect"));
    }

    async fn reviews(
        self,
        handle: &SessionHandle,
        provider: &ScriptedProvider,
        preview: &CommandPreview,
        helper: bool,
        reads: &AtomicUsize,
        reports: &AtomicUsize,
    ) -> Vec<Duration> {
        let mut durations = Vec::new();
        let mut seen = provider.requests().len();
        for n in 1..=2 {
            let started = Instant::now();
            handle
                .invoke_typed_command(User, Scope, preview.clone(), Vec::new())
                .await
                .unwrap();
            commands::approve_lifecycle_with_timeout(
                handle,
                &["scope_finish"],
                Duration::from_secs(30),
            )
            .await;
            handle.wait_idle().await.unwrap();
            durations.push(started.elapsed());
            let requests = provider.requests();
            let bytes: usize = requests[seen..]
                .iter()
                .map(|request| request.body.len())
                .sum();
            println!("scope={n} body_bytes={bytes}");
            self.scope(&requests[seen..], n, helper);
            seen = requests.len();
            let state = replayed(handle).await;
            assert!(state.context.stack().unwrap().is_empty());
            assert_eq!(
                capability::active(state.context.head().unwrap()),
                BTreeSet::new()
            );
            assert_eq!(state.grants.active().count(), 0);
            assert_eq!(state.attempts.attempts().count(), n);
            assert_eq!(reads.load(Ordering::SeqCst), n);
            assert_eq!(reports.load(Ordering::SeqCst), n * usize::from(helper));
        }
        durations
    }

    async fn run(self, worker: Option<&Path>, shared_search: bool) {
        let fixture = review_fixture();
        let helper = worker.is_some();
        let cold_start = Instant::now();
        let (frozen, preview) = self.packages(&fixture, helper);
        // A second, never selected tool isolates the marginal cost of a
        // deferred definition in an epoch which already offers discovery.
        let mut tools = if shared_search {
            fixture.fixture_tools()
        } else {
            ToolRegistry::new()
        };
        let reads = Arc::new(AtomicUsize::new(0));
        let reports = Arc::new(AtomicUsize::new(0));
        let mut scheduler = register_reader(&mut tools, &frozen, &reads);
        if let Some(worker) = worker {
            register_report(&mut tools, &frozen, &fixture.root, worker, &reports).await;
        }
        let provider = ScriptedProvider::new(self.script(helper));
        for name in ["scope_finish", REPORT] {
            scheduler
                .rules
                .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
        }
        let prompt = SystemPrompt { blocks: vec![] };
        let preamble = if shared_search {
            RequestPreamble::assemble_with_deferred(&prompt, &tools, |tool| tool.name() == "change")
        } else {
            RequestPreamble::assemble(&prompt, &tools)
        };
        let engine = fixture
            .builder_with_preamble(
                provider.clone(),
                tools,
                true,
                fixture.project_store(),
                preamble,
                Some(&frozen),
            )
            .permissions(scheduler.clone())
            .interactive_approvals()
            .build();
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        handle.wait_idle().await.unwrap();
        let startup = cold_start.elapsed();
        let initial = provider.requests();
        self.ordinary(&initial, shared_search);
        let durations = self
            .reviews(&handle, &provider, &preview, helper, &reads, &reports)
            .await;
        provider.assert_finished();
        let requests = provider.requests();
        let session = handle.id();
        let before = handle.reader().offload(SessionReader::head).await.unwrap();
        engine.suspend().await.unwrap();
        drop(handle);
        drop(engine);
        fs::write(fixture.root.join(FILE), "changed after the review").unwrap();
        let store = fixture.project_store();
        let reader = SessionReader::open(&SessionEnv::for_project(&store), session).unwrap();
        let evidence = verify_receipts(&reader, &provider, helper).await;
        let (plain, xml) = inspect(&reader, evidence, &scheduler).await;
        let again = inspect(&reader, evidence, &scheduler).await;
        assert_eq!(again.0, plain);
        assert_eq!(again.1, xml);
        assert_eq!(before, reader.offload(SessionReader::head).await.unwrap());
        if self.deferred && self.section && !shared_search {
            let revision = preview.command().revision();
            drop(preview);
            drop(frozen);
            drop(scheduler);
            let (copy, restored, policy) = restore_review(reader, store, fixture, revision).await;
            assert!(!copy.root.join(FILE).try_exists().unwrap());
            let id = verify_receipts(&restored, &provider, helper).await;
            assert_eq!(id, evidence);
            assert_eq!(inspect(&restored, id, &policy).await, again);
            assert_eq!(before, restored.offload(SessionReader::head).await.unwrap());
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(reports.load(Ordering::SeqCst), 2 * usize::from(helper));
        assert_eq!(provider.requests().len(), requests.len());
        let total: usize = requests.iter().map(|r| r.body.len()).sum();
        println!(
            "{self:?} helper={helper} shared_search={shared_search} first={} requests={} total={} plain={} xml={} startup={startup:?} attempts={durations:?}",
            requests[0].body.len(),
            requests.len(),
            total,
            plain.len(),
            xml.len()
        );
    }
}

async fn register_report(
    tools: &mut ToolRegistry,
    packages: &FrozenPackages,
    root: &Path,
    worker: &Path,
    calls: &Arc<AtomicUsize>,
) {
    let sandbox = verona_sandbox::Settings {
        enabled: true,
        worker: Some(worker.to_owned()),
        ..verona_sandbox::Settings::default()
    }
    .configured(root)
    .unwrap();
    let implementation = PackagedTool::bind(
        packages,
        &report(),
        runtime(),
        sandbox.as_ref(),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    packages
        .register_tool(
            &SchemaCache::new(),
            tools,
            ToolBinding {
                alias: "report".parse().unwrap(),
                origin: ToolOrigin::extension("review".parse().unwrap()),
                default: FamilyDefault::Register,
                views: &BTreeMap::new(),
            },
            Counted::wrap(Arc::new(implementation), calls),
        )
        .unwrap();
}

// Import only the session bundle, then release the original store and
// remove the source project before binding any templates in the new one.
async fn restore_review(
    reader: SessionReader,
    store: Arc<ProjectStore>,
    fixture: Fixture,
    revision: Blake3Digest,
) -> (Fixture, SessionReader, SchedulerConfig) {
    let (copy, restored, target) = reader
        .offload(move |original| -> Result<_, ApiError> {
            let mut bytes = Vec::new();
            store.export_session(original.id(), &mut bytes).unwrap();
            let copy = Fixture::new();
            let target = copy.project_store();
            let state = target.import_session(bytes.as_slice()).unwrap();
            assert_eq!(state, original.state()?);
            let restored = SessionReader::open(&SessionEnv::for_project(&target), original.id())?;
            Ok((copy, restored, target))
        })
        .await
        .unwrap();
    drop(reader);
    let source = fixture.root.clone();
    drop(fixture);
    assert!(!source.try_exists().unwrap());
    let policy = restored
        .offload(move |history| -> Result<_, ApiError> {
            let state = history.state()?;
            let invocation = state.invocations.records().next().unwrap();
            let packages =
                FrozenPackages::for_invocation(target.objects().as_ref(), &invocation.input)
                    .unwrap()
                    .unwrap();
            assert_eq!(review_command(&packages).revision(), revision);
            Ok(SchedulerConfig {
                views: Arc::new(reader::views(&packages, &SchemaCache::new())),
                ..SchedulerConfig::default()
            })
        })
        .await
        .unwrap();
    (copy, restored, policy)
}

async fn verify_receipts(
    history: &SessionReader,
    provider: &ScriptedProvider,
    helper: bool,
) -> OperationId {
    let requests = provider.requests();
    history
        .offload(move |reader| -> Result<_, ApiError> {
            let state = reader.state()?;
            let head = reader.head()?;
            let mut records: Vec<_> = state.invocations.records().collect();
            records.sort_by_key(|r| r.input.observed_through_seq);
            assert_eq!(records.len(), requests.len());
            for (record, sent) in records.iter().zip(&requests) {
                let frozen = reader.invocation_at(record.invocation_id(), head)?.unwrap();
                assert!(frozen.record.model_received());
                assert_eq!(frozen.request.as_slice(), sent.body.as_ref());
                assert_eq!(frozen.source_map.as_ref(), Some(&sent.source_map));
            }
            let mut matches = BTreeMap::new();
            let mut reports = 0;
            for operation in state.operations.records() {
                let Some(reference) = operation.result_ref else {
                    continue;
                };
                let result: Value =
                    serde_json::from_slice(&reader.object(reference)?.bytes).unwrap();
                let native = &result["native"];
                if native.is_null() {
                    continue;
                }
                assert_eq!(operation.state, OperationState::Completed);
                assert_eq!(native["operation_id"], json!(operation.id));
                assert_eq!(native["status"], "success", "{result}");
                if native["alias"] == "report" {
                    assert_eq!(native["evidence"]["value"], "3 matching lines");
                    reports += 1;
                    continue;
                }
                assert_eq!(native["alias"], "read");
                assert_eq!(native["completeness"], "complete");
                let captured = &native["evidence"]["value"];
                let lines: Vec<_> = SOURCE.split_inclusive('\n').collect();
                assert_eq!(captured["scan_complete"], true);
                assert_eq!(captured["source_stable"], true);
                assert_eq!(captured["scanned_lines"], lines.len());
                assert_eq!(captured["windows"], json!([
                    {"start_line":2, "end_line":6, "match_lines":[3,5], "text":lines[1..6].concat()},
                    {"start_line":9, "end_line":10, "match_lines":[10], "text":lines[8..10].concat()}
                ]));
                assert_eq!(
                    native["source_version"],
                    json!(Blake3Digest::of(SOURCE.as_bytes()))
                );
                assert_eq!(
                    result["presentation"]["windows"],
                    json!({"shown":2,"omitted":0})
                );
                let request: Value =
                    serde_json::from_slice(&reader.object(operation.request_ref)?.bytes).unwrap();
                assert_eq!(request["name"], "read.matches");
                assert_eq!(
                    request["arguments"],
                    json!({"path":FILE,"patterns":["retry","limit"],"before":1,"after":1})
                );
                assert!(
                    matches
                        .insert(
                            request["id"].as_str().unwrap().to_owned(),
                            (operation.id, operation.origin_attempt_id)
                        )
                        .is_none()
                );
            }
            assert_eq!(reports, 2 * usize::from(helper));
            assert_eq!(matches.len(), 2);
            let mut evidence = Vec::new();
            for attempt in state.attempts.attempts() {
                let closure = state.context.closure(attempt.id).unwrap();
                let outcome = state.context.outcome(closure.outcome_id.unwrap()).unwrap();
                assert_eq!(
                    outcome.contract_check.as_ref().unwrap().result,
                    ContractResult::Met
                );
                let value: Value =
                    serde_json::from_slice(&reader.object(outcome.structured_ref.unwrap())?.bytes)
                        .unwrap();
                assert_eq!(value["lines"], json!([3, 5, 10]));
                let id = value["evidence"].as_str().unwrap();
                assert_eq!(matches[id].1, Some(attempt.id));
                evidence.push(id.to_owned());
            }
            evidence.sort();
            assert_eq!(evidence, ["matches-1", "matches-2"]);
            Ok(matches["matches-1"].0)
        })
        .await
        .unwrap()
}

async fn inspect(
    history: &SessionReader,
    id: OperationId,
    scheduler: &SchedulerConfig,
) -> (String, String) {
    let session = history.id();
    let mut displays = Vec::new();
    for name in ["plain", "xml"] {
        let label: ResourceLabel = format!("@builtin//read:{name}").parse().unwrap();
        let policy = scheduler.clone();
        let result = history
            .offload(move |reader| {
                reader.inspect_result(
                    id,
                    ResultView::Template(&policy.views[&label]),
                    &policy,
                    |owner, operation| owner == session && operation == id,
                )
            })
            .await
            .unwrap();
        assert_eq!(result.presentation.status, ViewStatus::Rendered);
        assert!(result.text.contains("retry </window> & reconnect"));
        assert!(!result.text.contains("changed after the review"));
        displays.push(result.text);
    }
    assert!(displays[0].contains("Lines 2–6 (hits 3, 5)"));
    assert!(displays[0].contains("Lines 9–10 (hits 10)"));
    assert!(displays[1].contains("<window lines=\"2-6\" hits=\"3,5\">"));
    assert!(displays[1].contains("<window lines=\"9-10\" hits=\"10\">"));
    (displays.remove(0), displays.remove(0))
}

#[tokio::test]
async fn compare_the_same_review_across_four_disclosure_choices() {
    for deferred in [true, false] {
        for section in [true, false] {
            Review { deferred, section }.run(None, false).await;
        }
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn a_supervised_transform_uses_the_checked_review_inputs() {
    let worker = std::env::var_os("VERONA_TEST_NONO").unwrap();
    Review {
        deferred: true,
        section: true,
    }
    .run(Some(Path::new(&worker)), false)
    .await;
}

#[tokio::test]
async fn measure_the_marginal_cost_when_discovery_is_already_present() {
    for deferred in [true, false] {
        Review {
            deferred,
            section: true,
        }
        .run(None, true)
        .await;
    }
}

#[tokio::test]
async fn a_stopped_scan_and_an_omitted_window_have_different_receipts() {
    for stopped in [true, false] {
        let fixture = review_fixture();
        let (frozen, _) = Review {
            deferred: false,
            section: true,
        }
        .packages(&fixture, false);
        let mut tools = ToolRegistry::new();
        if stopped {
            // Hit 10 exceeds the reader's normal line length limit.
            let long = SOURCE.replace(
                "reconnect",
                &"x".repeat(verona_tools_fs::read::DEFAULT_MAX_LINE_CHARS + 1),
            );
            fs::write(fixture.root.join(FILE), long).unwrap();
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let mut scheduler = register_reader(&mut tools, &frozen, &reads);
        if !stopped {
            scheduler.spill = SpillPolicy::default().with_override(
                "read.matches",
                SpillLimits::new(ByteSize::new(475), BaselineTokens::new(4000)),
            );
        }
        let script = Script::new()
            .turn(Turn::new().tool_call(
                "scan",
                "read_matches",
                json!({
                     "path":FILE,"patterns":["retry","limit"],"before":1,"after":1
                }),
            ))
            .turn(Turn::new().text("Check coverage."));
        let provider = ScriptedProvider::new(script);
        let engine = fixture
            .builder_with_resources(provider.clone(), tools, false, &[], None, Some(&frozen))
            .permissions(scheduler)
            .build();
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        handle.wait_idle().await.unwrap();
        provider.assert_finished();
        let requests = provider.requests();
        let sent = std::str::from_utf8(&requests[1].body).unwrap();
        let expected = if stopped {
            "Scan incomplete. Showing 1 of 1 captured windows. 0 omitted."
        } else {
            "Scan complete. Showing 1 of 2 captured windows. 1 omitted."
        };
        assert!(
            sent.contains(expected),
            "missing coverage header {expected}"
        );
        assert!(sent.contains("Lines 2–6 (hits 3, 5)"));
        assert!(!sent.contains("retry </window> & reconnect"));
        let rows = handle
            .reader()
            .offload(move |history| -> Result<_, ApiError> {
                let state = history.state()?;
                let mut rows = Vec::new();
                for op in state.operations.records() {
                    let Some(reference) = op.result_ref else {
                        continue;
                    };
                    let result: Value =
                        serde_json::from_slice(&history.object(reference)?.bytes).unwrap();
                    if result["native"]["alias"] == "read" {
                        rows.push(result);
                    }
                }
                Ok(rows)
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let captured = &rows[0]["native"]["evidence"]["value"];
        assert_eq!(captured["scan_complete"], !stopped);
        assert_eq!(captured["scanned_lines"], if stopped { 9 } else { 10 });
        assert_eq!(
            captured["windows"].as_array().unwrap().len(),
            if stopped { 1 } else { 2 }
        );
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
}
