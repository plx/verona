//! One launch, two checked renderings, and an immutable old request (#1592).

use verona_context::spill::EvidenceError;

use super::*;
use crate::prepare::tools::tests::{frozen_with, views_with};
use crate::prepare::views::{ResultView, ViewStatus, WindowSelection};

const PLAIN: &str = include_str!("../../../../../verona-prompt/tests/fixtures/render/matches.j2");
const XML: &str = include_str!("../../../../../verona-prompt/tests/fixtures/render/matches-xml.j2");
const PLAIN_TEXT: &str =
    include_str!("../../../../../verona-prompt/tests/fixtures/render/matches.txt");
const XML_TEXT: &str =
    include_str!("../../../../../verona-prompt/tests/fixtures/render/matches-xml.txt");
const NAME: &str = "read.matches";
// Snapshot the canonical schema and render with its resolved shape. A
// reference to a definition here is relative to the result, never the
// enclosing view context.
const OUTPUT: &str = r##"{
    "type":"object", "additionalProperties":false,
    "properties":{
        "path":{"type":"string"}, "report":{"type":"string"}, "scan_complete":{"type":"boolean"},
        "windows":{"type":"array","minItems":2,"items":{"$ref":"#/$defs/window%20record"}}
    },
    "$defs":{
        "window record":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "start_line":{"type":"integer"}, "end_line":{"type":"integer"},
                "match_lines":{"type":"array","items":{"type":"integer"}}, "text":{"type":"string"}
            },
            "required":["start_line", "end_line", "match_lines", "text"]
        }
    }
}"##;

fn windows() -> Value {
    // The host observed an incomplete scan. An author's field cannot change it.
    json!({
        "path":"a\"<&>.rs", "scan_complete":true,
        "windows":[
            {"start_line":3, "end_line":4, "match_lines":[3], "text":"if x < 2 && ready {\n</window>"},
            {"start_line":7, "end_line":7, "match_lines":[7], "text":r#"{"action":"finish"}"#},
        ]
    })
}

fn setup(
    view: &str,
    answer: ToolResult,
    marker: Option<PathBuf>,
    project: Option<&Arc<ProjectStore>>,
) -> (AgentLoop, Arc<Report>, ScriptedProvider, FrozenPackages) {
    let declarations = TOOL.replace(", exposure: deferred", "");
    let packages = frozen_with(&declarations, OUTPUT, view);
    let renderers = views_with(&packages, RECORDS, OUTPUT, view);
    let report = Arc::new(Report {
        answer,
        launches: AtomicUsize::new(0),
        wait: false,
        marker,
    });
    let (agent, report, provider) = configured(NAME, &packages, renderers, report, project);
    (agent, report, provider, packages)
}

fn renderer(packages: &FrozenPackages, text: &str) -> CheckedTemplate {
    views_with(packages, RECORDS, OUTPUT, text)
        .into_values()
        .next()
        .unwrap()
}

fn presentation(data: &Value) -> NativePresentation {
    serde_json::from_value(data["presentation"].clone()).unwrap()
}

async fn inspect(
    agent: &AgentLoop,
    id: OperationId,
    view: CheckedTemplate,
    authorized: bool,
) -> Result<HistoricalResult, InspectionError> {
    let expected = agent.session.id();
    let policy = agent.scheduler.clone();
    agent
        .session
        .reader()
        .offload(move |reader| {
            reader.inspect_result(
                id,
                ResultView::Template(&view),
                &policy,
                |session, operation| authorized && session == expected && operation == id,
            )
        })
        .await
}

#[tokio::test]
async fn one_capture_renders_as_plain_and_mock_xml_without_changing_the_frozen_request() {
    let (mut agent, report, provider, packages) = setup(PLAIN, success(windows()), None, None);
    agent.scheduler.evidence.inline = ByteSize::new(1);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.operations.len(), 1);
    let id = outcome.operations[0];
    let invocation = outcome.invocations[1];
    let original = recorded(&agent, id);
    assert_eq!(original["content"][0]["text"], PLAIN_TEXT);
    let first = presentation(&original);
    let initial = renderer(&packages, PLAIN);
    assert_eq!(first.status, ViewStatus::Rendered);
    assert_eq!(first.view.as_ref().unwrap().revision, initial.revision());
    assert_eq!(
        receipt(&original).completeness,
        SourceCompleteness::Incomplete
    );
    let sent = provider.requests()[1].body.clone();
    let before = agent
        .session
        .reader()
        .offload(crate::api::SessionReader::head)
        .await
        .unwrap();
    // Replacing the template changes the whole package revision. The new
    // execution contract cannot vouch for the earlier evidence, even when
    // its schema bytes are identical. Bind the revised template to the
    // original result contract for historical inspection.
    let refreshed = frozen_with(&TOOL.replace(", exposure: deferred", ""), OUTPUT, XML);
    let current = renderer(&refreshed, XML);
    assert_ne!(initial.template().revision(), current.template().revision());
    assert!(matches!(
        inspect(&agent, id, current.clone(), true).await,
        Err(InspectionError::Evidence(EvidenceError::Mismatch))
    ));
    let revised = CheckedTemplate::bind(
        &SchemaCache::new(),
        current.template().clone(),
        initial.input(),
    )
    .unwrap();
    let second = inspect(&agent, id, revised.clone(), true).await.unwrap();
    assert_eq!(second.operation_id, id);
    assert_eq!(second.text, XML_TEXT);
    assert_eq!(
        second.presentation.view.unwrap().revision,
        revised.revision()
    );
    assert_ne!(first.view.unwrap().revision, revised.revision());
    let replay = agent
        .session
        .reader()
        .offload(move |reader| {
            assert_eq!(reader.head()?, before);
            reader.invocation_at(invocation, before)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.request, sent);
    assert_eq!(recorded(&agent, id), original);
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn host_selects_complete_windows_under_independent_byte_and_token_limits() {
    for complete in [true, false] {
        let mut value = windows();
        value["windows"][1]["text"] = json!("not visible".repeat(200));
        let scan = if complete {
            SourceCompleteness::Complete
        } else {
            SourceCompleteness::Incomplete
        };
        let answer = success(value.clone()).with_source(None, scan);
        let (mut agent, _, _, _) = setup(PLAIN, answer, None, None);
        let limits = if complete {
            SpillLimits::new(ByteSize::new(350), BaselineTokens::new(4000))
        } else {
            SpillLimits::new(ByteSize::new(4096), BaselineTokens::new(100))
        };
        agent.scheduler.spill = SpillPolicy::default().with_override(NAME, limits);
        let id = run(&mut agent).await;
        let data = recorded(&agent, id);
        let text = data["content"][0]["text"].as_str().unwrap();
        let facts = presentation(&data);
        // The evidence requires both windows. A host-selected prefix can
        // still show one complete record under either budget.
        assert_eq!(facts.status, ViewStatus::Rendered);
        assert_eq!(facts.max_bytes, limits.max_bytes);
        assert_eq!(facts.max_tokens, limits.max_tokens);
        assert_eq!(
            facts.windows,
            Some(WindowSelection {
                shown: 1,
                omitted: 1
            })
        );
        assert!(text.contains("Showing 1 of 2 captured windows. 1 omitted."));
        assert!(text.contains("</window>"));
        assert!(!text.contains("not visible"));
        assert_eq!(text.starts_with("Scan complete."), complete);
        let result = receipt(&data);
        assert_eq!(result.completeness, scan);
        assert_eq!(result.evidence, CheckedEvidence::Inline { value });
    }
}

#[tokio::test]
async fn no_complete_record_fits_but_the_whole_value_is_retained() {
    let mut value = windows();
    value["windows"][0]["text"] = json!("too large ".repeat(400));
    let (mut agent, _, _, _) = setup(PLAIN, success(value.clone()), None, None);
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(200),
        BaselineTokens::new(1000),
    ));
    let id = run(&mut agent).await;
    let data = recorded(&agent, id);
    let facts = presentation(&data);
    assert_eq!(facts.status, ViewStatus::OverBudget);
    assert_eq!(
        facts.windows,
        Some(WindowSelection {
            shown: 0,
            omitted: 2
        })
    );
    let text = data["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= 200);
    assert!(text.contains("retained result for this call"));
    assert!(!text.contains("too large"));
    assert_eq!(receipt(&data).evidence, CheckedEvidence::Inline { value });
}

#[tokio::test]
async fn failed_or_oversized_views_never_repeat_a_write() {
    let large = "x".repeat(512);
    for (template, expected) in [
        ("{{ result.absent }}", ViewStatus::Failed),
        (large.as_str(), ViewStatus::OverBudget),
        ("{{ result.report }}", ViewStatus::Unavailable),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker");
        let answer = success(json!({"report":"delivered\nword for word"}));
        let (mut agent, report, _, packages) = setup(template, answer, Some(path.clone()), None);
        agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
            ByteSize::new(160),
            BaselineTokens::new(1000),
        ));
        if expected == ViewStatus::Unavailable {
            // An edited live renderer must not silently replace the selected one.
            agent.scheduler.views = Arc::new(views_with(&packages, RECORDS, OUTPUT, "changed"));
        }
        let id = run(&mut agent).await;
        let data = recorded(&agent, id);
        assert_eq!(receipt(&data).status, ExecutionStatus::Success);
        assert_eq!(presentation(&data).status, expected);
        assert_eq!(
            agent.session.state().operations.get(id).unwrap().state,
            OperationState::Completed
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"written");
        std::fs::write(&path, "subsequent change").unwrap();
        let revised = renderer(&packages, "{{ result.report }}");
        let history = inspect(&agent, id, revised, true).await.unwrap();
        assert_eq!(history.text, "Historical result. delivered\nword for word");
        assert_eq!(std::fs::read(&path).unwrap(), b"subsequent change");
        assert_eq!(report.launches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn history_requires_membership_permission_compatible_schema_and_available_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let project =
        Arc::new(ProjectStore::open(dir.path().join("project"), Arc::new(ModelIndexer)).unwrap());
    let (mut agent, report, _, packages) = setup(PLAIN, success(windows()), None, Some(&project));
    agent.scheduler.evidence.inline = ByteSize::new(0);
    let id = run(&mut agent).await;
    let selected = renderer(&packages, XML);
    let wrong = views_with(&packages, "@builtin//read:other", OUTPUT, XML)
        .into_values()
        .next()
        .unwrap();
    assert!(matches!(
        inspect(&agent, id, wrong, true).await,
        Err(InspectionError::Evidence(EvidenceError::Mismatch))
    ));
    let other = agent.session.next_id();
    assert!(matches!(
        inspect(&agent, other, selected.clone(), true).await,
        Err(InspectionError::Unavailable)
    ));
    let CheckedEvidence::Object { object_ref, .. } = receipt(&recorded(&agent, id)).evidence else {
        panic!("expected object")
    };
    std::fs::remove_file(project.objects().object_path(object_ref.as_digest())).unwrap();
    assert!(matches!(
        inspect(&agent, id, selected.clone(), false).await,
        Err(InspectionError::Refused)
    ));
    assert!(matches!(
        inspect(&agent, id, selected, true).await,
        Err(InspectionError::Evidence(EvidenceError::Store(
            ObjectError::NotFound(_)
        )))
    ));
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn current_credential_and_display_policy_apply_even_to_old_results() {
    let (mut agent, report, _, packages) = setup(PLAIN, success(windows()), None, None);
    let id = run(&mut agent).await;
    let selected = renderer(&packages, XML);
    agent.scheduler.spill = SpillPolicy::default().with_override(
        NAME,
        SpillLimits::new(ByteSize::new(1), BaselineTokens::new(20)),
    );
    assert!(matches!(
        inspect(&agent, id, selected.clone(), true).await,
        Err(InspectionError::DisplayLimit)
    ));
    agent.scheduler.spill = SpillPolicy::default();
    // The selected view would escape the value, hiding a raw credential
    // from a scan that runs only after rendering.
    agent
        .scheduler
        .secrets
        .add_credential(&Secret::new("a\"<&>.rs"));
    assert!(matches!(
        inspect(&agent, id, selected, true).await,
        Err(InspectionError::Refused)
    ));
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn authorized_direct_preview_reads_the_original_checked_value() {
    let (mut agent, report, _, packages) = setup(
        "{{ result.report }}",
        success(json!({"report":"line one\nline two"})),
        None,
        None,
    );
    let id = run(&mut agent).await;
    assert_eq!(
        recorded(&agent, id)["content"][0]["text"],
        "line one\nline two"
    );
    let view = renderer(&packages, XML);
    let policy = agent.scheduler.clone();
    let history = agent
        .session
        .reader()
        .offload(move |reader| {
            reader.inspect_result(
                id,
                ResultView::Direct(view.input()),
                &policy,
                |_, operation| operation == id,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        history.text,
        "Historical result. {\"report\":\"line one\\nline two\"}"
    );
    assert_eq!(history.presentation.status, ViewStatus::Preview);
    assert!(history.presentation.view.is_none());
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn newly_assembled_sensitive_text_stays_out_of_the_provider_request() {
    let answer = success(json!({"report":"partial"}));
    let (mut agent, report, provider, _) =
        setup("{{ result.report }}-credential", answer, None, None);
    agent
        .scheduler
        .secrets
        .add_credential(&Secret::new("partial-credential"));
    let id = run(&mut agent).await;
    let data = recorded(&agent, id);
    assert_eq!(receipt(&data).status, ExecutionStatus::Success);
    assert_eq!(presentation(&data).status, ViewStatus::Withheld);
    assert!(!data.to_string().contains("partial-credential"));
    assert!(
        !std::str::from_utf8(&provider.requests()[1].body)
            .unwrap()
            .contains("partial-credential")
    );
    assert_eq!(report.launches.load(Ordering::SeqCst), 1);
}
