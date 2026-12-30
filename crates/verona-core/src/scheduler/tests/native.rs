//! Native success, interruption, retention and portable operation receipts (#1590).

mod views;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use verona_store::{
    catalog::ModelIndexer,
    layout::ProjectStore,
    objects::{ObjectError, ObjectStore},
};
use verona_tools::result::{
    CheckedEvidence, EffectCertainty, ExecutionStatus, NativeResult, SourceCompleteness,
};
use verona_tools::tool::{FamilyDefault, NativeMode, NativeTool};
use verona_tools::validate::SchemaCache;
use verona_types::MediaType;

use super::*;
use crate::prepare::packages::FrozenPackages;
use crate::prepare::tools::{
    ToolBinding,
    tests::{RECORDS, TOOL, bind, frozen, views},
};

struct Report {
    answer: ToolResult,
    launches: AtomicUsize,
    wait: bool,
    marker: Option<PathBuf>,
}

#[async_trait]
impl NativeTool for Report {
    fn meta(&self) -> ToolMeta {
        if self.marker.is_some() {
            ToolMeta::conservative()
        } else {
            ToolMeta::read_only()
        }
    }

    async fn call(
        &self,
        _: &NativeMode,
        ctx: &ToolContext,
        _: Value,
    ) -> Result<ToolResult, ToolError> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        if let Some(marker) = &self.marker {
            tokio::fs::write(marker, b"written").await.unwrap();
        }
        if self.wait {
            ctx.cancellation().cancelled().await;
        }
        Ok(self.answer.clone())
    }
}

fn fixture(
    answer: ToolResult,
    wait: bool,
    project: Option<&Arc<ProjectStore>>,
) -> (AgentLoop, Arc<Report>, ScriptedProvider) {
    let frozen = frozen(TOOL);
    let report = Arc::new(Report {
        answer,
        launches: AtomicUsize::new(0),
        wait,
        marker: None,
    });
    let renderers = views(&frozen, RECORDS);
    configured("read", &frozen, renderers, report, project)
}

fn configured(
    name: &str,
    frozen: &FrozenPackages,
    renderers: BTreeMap<ResourceLabel, CheckedTemplate>,
    report: Arc<Report>,
    project: Option<&Arc<ProjectStore>>,
) -> (AgentLoop, Arc<Report>, ScriptedProvider) {
    let mut registry = ToolRegistry::new();
    frozen
        .register_tool(
            &SchemaCache::new(),
            &mut registry,
            ToolBinding {
                alias: "read".parse().unwrap(),
                origin: ToolOrigin::Builtin,
                default: FamilyDefault::Register,
                views: &renderers,
            },
            Arc::<Report>::clone(&report),
        )
        .unwrap();
    let (memory, mut setup) = loop_fixture(Script::new(), vec![], None, RequestPreamble::assemble);
    let session = project.map_or(memory, |project| {
        Session::create(SessionEnv::for_project(project)).unwrap()
    });
    let request = verona_context::tool_catalog::FrozenMode::bind(
        registry.get(name).unwrap().native_mode().unwrap(),
    );
    let provider = ScriptedProvider::new(two_turns(
        Turn::new().tool_call("a", request.spelling(name), json!({"path":"file"})),
        "a",
    ));
    setup.preamble = bind(frozen, &registry, &session);
    setup.adapter = Arc::new(provider.clone());
    setup.tools = Arc::new(registry);
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent.scheduler.views = Arc::new(renderers);
    if report.marker.is_some() {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    agent
        .submit(&Item::text(Role::User, "Run the check."))
        .unwrap();
    (agent, report, provider)
}

fn success(value: Value) -> ToolResult {
    ToolResult::text("discard this pre-rendered claim")
        .with_structured(value)
        .with_source(
            Some(Blake3Digest::of(b"source bytes")),
            SourceCompleteness::Incomplete,
        )
        .with_execution(ExecutionStatus::Success, EffectCertainty::Known)
}

async fn run(agent: &mut AgentLoop) -> OperationId {
    let outcome = agent.run().await.unwrap();
    let [id] = outcome.operations.as_slice() else {
        panic!("expected exactly one call")
    };
    *id
}

fn receipt(data: &Value) -> NativeResult {
    serde_json::from_value(data["native"].clone()).unwrap()
}

#[tokio::test]
async fn one_string_reaches_the_model_without_host_metadata_or_duplicate_json() {
    let text = "a unique answer\nwith a newline";
    let (mut agent, report, provider) = fixture(success(json!(text)), false, None);
    let id = run(&mut agent).await;
    let data = recorded(&agent, id);
    assert_eq!(data["content"][0]["text"], text);
    assert!(data.get("structured").is_none());
    let result = receipt(&data);
    assert_eq!(result.operation_id, id);
    assert_eq!(result.mode.mode.as_str(), "default");
    assert_eq!(result.status, ExecutionStatus::Success);
    assert_eq!(result.effects, EffectCertainty::Known);
    assert_eq!(
        result.source_version,
        Some(Blake3Digest::of(b"source bytes"))
    );
    assert_eq!(result.completeness, SourceCompleteness::Incomplete);
    assert_eq!(
        result.evidence,
        CheckedEvidence::Inline { value: json!(text) }
    );
    let requests = provider.requests();
    let sent = std::str::from_utf8(&requests[1].body).unwrap();
    assert_eq!(sent.matches("a unique answer").count(), 1);
    for absent in [
        "discard this",
        "source_version",
        "retention",
        "completeness",
    ] {
        assert!(!sent.contains(absent));
    }
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

/// Even a mapped definition can have lost its body. The direct call
/// and the fallback must use the adapter's actual delivery record (#1593).
#[tokio::test]
async fn dispatch_requires_a_complete_mode_and_its_own_fallback_envelope() {
    use std::borrow::Cow;
    use verona_provider::adapter::{Change, Transformation};

    let (mut agent, _, provider) = fixture(success(json!("file")), false, None);
    run(&mut agent).await;
    provider.push(Turn::new().tool_call("find", "tool_search", json!({"query":"read.matches"})));
    provider.push(Turn::new().text("Done."));
    agent
        .submit(&Item::text(Role::User, "Find matching windows."))
        .unwrap();
    agent.run().await.unwrap();
    provider.assert_finished();

    let request = provider.canonical_requests().pop().unwrap();
    let map = provider.requests().pop().unwrap().source_map;
    let load = request
        .items
        .iter()
        .find(|i| i.tool_load.is_some())
        .unwrap();
    let fallback = request
        .preamble
        .tools
        .iter()
        .find(|t| t.spec.name() == "call_tool")
        .unwrap();
    let refused = |changes: &[Transformation]| {
        let presented = Presented::of(
            &request,
            &agent.setup.preamble,
            agent.session.epoch().unwrap().preamble_ref,
            &map,
            changes,
        );
        let args = json!({"path":"file"});
        let mut calls = Cow::Owned(vec![
            ToolCallBlock::new("direct", "read_matches", args.clone()),
            ToolCallBlock::new(
                "manual",
                "call_tool",
                json!({"name":"read_matches","arguments":args}),
            ),
        ]);
        let mut refusals = BTreeMap::new();
        agent
            .resolve_dispatch(&presented, &mut calls, &mut refusals)
            .unwrap();
        refusals.into_keys().collect::<Vec<_>>()
    };
    assert_eq!(refused(&[]), Vec::<usize>::new());
    for change in [
        Change::Omitted {
            reason: "adapter limit".into(),
        },
        Change::Truncated {
            original_bytes: 30,
            kept_bytes: 10,
            reason: "adapter limit".into(),
        },
    ] {
        let loss = |source| Transformation {
            source,
            block: None,
            change: change.clone(),
        };
        assert_eq!(refused(&[loss(load.source.clone())]), [0, 1]);
        assert_eq!(refused(&[loss(fallback.source.clone())]), [1]);
    }
}

#[tokio::test]
async fn malformed_success_never_becomes_checked_evidence() {
    for answer in [
        success(json!({"private":"invalid output"})),
        ToolResult::text("invalid output"),
    ] {
        let (mut agent, report, provider) = fixture(answer, false, None);
        let id = run(&mut agent).await;
        let data = recorded(&agent, id);
        assert!(!data.to_string().contains("invalid output"));
        assert!(
            !std::str::from_utf8(&provider.requests()[1].body)
                .unwrap()
                .contains("invalid output")
        );
        assert_eq!(
            receipt(&data).status,
            ExecutionStatus::OutputContractFailure
        );
        assert_eq!(receipt(&data).evidence, CheckedEvidence::None);
        assert_eq!(
            agent.session.state().operations.get(id).unwrap().state,
            OperationState::Failed
        );
        assert_eq!(report.launches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn refusal_and_timeout_never_infer_an_unobserved_success() {
    let (mut agent, report, _) = fixture(success(json!("never")), false, None);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::deny(ToolSelector::name("read")));
    let id = run(&mut agent).await;
    let result = receipt(&recorded(&agent, id));
    assert_eq!(result.status, ExecutionStatus::Rejected);
    assert_eq!(result.effects, EffectCertainty::NotStarted);
    assert_eq!(report.launches.load(Ordering::SeqCst), 0);

    for interrupted in [true, false] {
        let answer = if interrupted {
            ToolResult::error("stopped after dispatch")
                .with_execution(ExecutionStatus::Interrupted, EffectCertainty::Unknown)
        } else {
            success(json!("late completion"))
        };
        let (mut agent, report, _) = fixture(answer, true, None);
        agent.scheduler.timeout = Duration::from_millis(25);
        let id = run(&mut agent).await;
        let state = agent.session.state().operations.get(id).unwrap().state;
        if interrupted {
            assert_eq!(state, OperationState::Unknown);
            let result = receipt(&unknown_recorded(&agent, id));
            assert_eq!(result.status, ExecutionStatus::Interrupted);
            assert_eq!(result.effects, EffectCertainty::Unknown);
        } else {
            assert_eq!(state, OperationState::Completed);
            assert_eq!(
                receipt(&recorded(&agent, id)).status,
                ExecutionStatus::Success
            );
        }
        assert_eq!(report.launches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn sensitive_and_oversized_values_cannot_leave_partial_evidence() {
    let value = json!("private credential");
    let bytes = serde_json::to_vec(&value).unwrap();
    let limit = ByteSize::new(10);
    for redacted in [true, false] {
        let (mut agent, report, _) = fixture(success(value.clone()), false, None);
        agent.scheduler.evidence.inline = ByteSize::new(0);
        let expected = if redacted {
            agent
                .scheduler
                .secrets
                .add_credential(&Secret::new("credential"));
            CheckedEvidence::Redacted
        } else {
            agent.scheduler.evidence.retained = limit;
            CheckedEvidence::OverLimit {
                bytes: ByteSize::from_len(bytes.len()),
                limit,
            }
        };
        let id = run(&mut agent).await;
        let data = recorded(&agent, id);
        assert!(!data.to_string().contains("private credential"));
        let result = receipt(&data);
        assert_eq!(result.evidence, expected);
        assert_eq!(result.status, ExecutionStatus::Success);
        assert_eq!(result.completeness, SourceCompleteness::Incomplete);
        assert!(
            !agent
                .session
                .store()
                .exists(&Blake3Digest::of(&bytes))
                .unwrap()
        );
        assert_eq!(report.launches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn bundles_follow_only_host_evidence_references() {
    let dir = tempfile::tempdir().unwrap();
    let open =
        |name| Arc::new(ProjectStore::open(dir.path().join(name), Arc::new(ModelIndexer)).unwrap());
    let source = open("source");
    let unrelated = source
        .objects()
        .put(&MediaType::OCTET_STREAM, b"unrelated object")
        .unwrap()
        .meta
        .object_ref();
    let text = json!({"native":{"evidence":{"retention":"object","object_ref":unrelated}}})
        .to_string()
        .repeat(24);
    let (mut agent, report, _) = fixture(success(json!(text)), false, Some(&source));
    agent.scheduler.evidence.inline = ByteSize::new(48);
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(120),
        BaselineTokens::new(120),
    ));
    let id = run(&mut agent).await;
    let data = recorded(&agent, id);
    assert!(data["content"][0]["text"].as_str().unwrap().len() <= 120);
    assert!(data.get("truncation").is_none());
    let checked = receipt(&data);
    let CheckedEvidence::Object { object_ref, .. } = checked.evidence else {
        panic!("expected complete object")
    };
    let session_id = agent.session.id();
    drop(agent);
    let mut bundle = vec![];
    source.export_session(session_id, &mut bundle).unwrap();
    let target = open("target");
    target.import_session(&bundle[..]).unwrap();
    let restored = Session::open(SessionEnv::for_project(&target), session_id).unwrap();
    let reference = restored
        .state()
        .operations
        .get(id)
        .unwrap()
        .result_ref
        .unwrap();
    let raw = restored.store().get(reference.as_digest()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&raw.bytes).unwrap(), data);
    let object = restored.store().get(object_ref.as_digest()).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&object.bytes).unwrap(),
        text
    );
    assert!(matches!(
        restored.store().get(unrelated.as_digest()),
        Err(ObjectError::NotFound(_))
    ));
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn evidence_storage_failure_does_not_retry_or_reclassify_the_operation() {
    let dir = tempfile::tempdir().unwrap();
    let source =
        Arc::new(ProjectStore::open(dir.path().join("source"), Arc::new(ModelIndexer)).unwrap());
    let value = json!("stored once");
    let encoded = serde_json::to_vec(&value).unwrap();
    // Leave a valid header so a deduplicating put can still succeed.
    // Checking this entry's bytes must fail before publishing a receipt.
    let existing = source.objects().put(&MediaType::JSON, &encoded).unwrap();
    let path = source.objects().object_path(&existing.meta.digest);
    let mut corrupt = std::fs::read(&path).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(path, corrupt).unwrap();
    let (mut agent, report, _) = fixture(success(value), false, Some(&source));
    agent.scheduler.evidence.inline = ByteSize::new(0);
    let id = run(&mut agent).await;
    let data = recorded(&agent, id);
    let result = receipt(&data);
    assert_eq!(result.status, ExecutionStatus::Success);
    assert_eq!(result.evidence, CheckedEvidence::Unavailable);
    assert_eq!(
        agent.session.state().operations.get(id).unwrap().state,
        OperationState::Completed
    );
    assert!(!data.to_string().contains("stored once"));
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}
