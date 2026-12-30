//! Opt-in role sampling and roots through a real 2025 stdio server (#235).

#![cfg(test)]

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;
use verona_mcp::{
    Endpoint, Lifecycle, McpSource,
    legacy::{LegacyOptions, Message, Sample, Sampler},
};
use verona_roles::{
    prefs::SessionOverride,
    resolve::{ModelInfo, Resolution, Resolver, ResolverInput},
    role::RoleDef,
};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    registry::{ToolOrigin, ToolRegistry},
    result::ToolError,
    source::SourceTrust,
};

const LIMIT: Duration = Duration::from_secs(10);

fn endpoint(dir: &Path) -> Endpoint {
    let script = PathBuf::from(verona_testkit::package_path!("tests/fixtures/legacy.py"));
    Endpoint::Stdio {
        program: verona_testkit::checkout::python().into(),
        args: vec![script.into()],
        cwd: dir.to_owned(),
        secrets: verona_credentials::environment::SecretEnvironment::default(),
    }
}

fn resolve() -> Resolution {
    let mut input = ResolverInput::default();
    input
        .roles
        .insert("compatibility".into(), RoleDef::default());
    input.overrides.insert(
        "compatibility".into(),
        SessionOverride::new("offline", "approved-model"),
    );
    let available = BTreeSet::from(["offline".into()]);
    let catalog = BTreeMap::from([(
        ("offline".into(), "approved-model".into()),
        ModelInfo::default(),
    )]);
    Resolver::new(&input, &available, &catalog)
        .resolve(&"compatibility".into())
        .expect("resolve the host role")
}

#[derive(Default)]
struct LocalRole(Mutex<Vec<(Resolution, Sample)>>);

#[async_trait]
impl Sampler for LocalRole {
    async fn sample(&self, role: &Resolution, request: Sample) -> Option<String> {
        let approved = request.system_prompt.as_deref() == Some("suggested instruction");
        self.0
            .lock()
            .expect("role request log")
            .push((role.clone(), request));
        approved.then(|| "approved answer".to_owned())
    }
}

async fn mount(source: &Arc<McpSource>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    timeout(
        LIMIT,
        registry.attach_source(
            ToolOrigin::mcp("old".parse().unwrap()),
            SourceTrust::Untrusted,
            Arc::<McpSource>::clone(source),
        ),
    )
    .await
    .expect("catalogue deadline")
    .expect("register the 2025 server");
    registry
}

async fn probe(registry: &ToolRegistry, args: Value) -> Value {
    timeout(
        LIMIT,
        registry.try_call(
            "mcp__old__probe",
            &ToolContext::new(test_operation_id(1)),
            args,
        ),
    )
    .await
    .expect("tool deadline")
    .expect("call the probe")
    .structured
    .expect("structured callback report")
}

#[tokio::test]
async fn regular_connections_decline_every_legacy_callback() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(
        McpSource::connect(endpoint(dir.path()), Lifecycle::Auto, LIMIT)
            .await
            .unwrap(),
    );
    let result = probe(&mount(&source).await, json!({})).await;
    assert_eq!(result["capabilities"], json!({}));
    for name in ["roots", "unsolicited", "reply"] {
        assert_eq!(result[name]["error"]["code"], -32601, "{result}");
    }
    source.shutdown().await;
}

#[tokio::test]
async fn only_an_approved_directory_is_shared_while_it_remains_accessible() {
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::Builder::new()
        .prefix("approved #")
        .tempdir_in(dir.path())
        .unwrap();
    assert!(LegacyOptions::default().with_root("relative").is_err());
    let missing = LegacyOptions::default().with_root(dir.path().join("missing"));
    let cause = std::fs::metadata(dir.path().join("missing")).unwrap_err();
    assert_eq!(
        missing.unwrap_err().to_string(),
        format!("Invalid arguments: MCP root is not an accessible directory: {cause}")
    );
    let options = LegacyOptions::default()
        .with_root(root.path())
        .unwrap()
        .with_root(root.path())
        .unwrap();
    let source = Arc::new(
        McpSource::connect_legacy(endpoint(dir.path()), LIMIT, options)
            .await
            .unwrap(),
    );
    let registry = mount(&source).await;
    let result = probe(&registry, json!({})).await;
    assert_eq!(result["capabilities"], json!({"roots":{}}));
    let uri = url::Url::from_directory_path(root.path().canonicalize().unwrap()).unwrap();
    assert_eq!(
        result["roots"]["result"]["roots"],
        json!([{"uri":uri.as_str()}])
    );
    assert_eq!(result["reply"]["error"]["code"], -32601);
    root.close().unwrap();
    assert_eq!(
        probe(&registry, json!({})).await["roots"]["result"]["roots"],
        json!([])
    );
    source.shutdown().await;
}

#[tokio::test]
async fn a_resolved_role_controls_sampling_across_a_server_restart() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(LocalRole::default());
    let options = LegacyOptions::default().with_sampling(
        resolve(),
        NonZeroU32::new(64).unwrap(),
        Arc::<LocalRole>::clone(&host),
    );
    let source = Arc::new(
        McpSource::connect_legacy(endpoint(dir.path()), LIMIT, options)
            .await
            .unwrap(),
    );
    for index in 0..2 {
        if index == 1 {
            source.restart().await.unwrap();
        }
        let registry = mount(&source).await;
        let result = probe(&registry, json!({})).await;
        assert_eq!(result["capabilities"], json!({"sampling":{}}));
        assert_eq!(result["roots"]["error"]["code"], -32601);
        assert_eq!(result["unsolicited"]["error"]["code"], -1);
        assert_eq!(
            result["reply"]["result"],
            json!({
                "role":"assistant","model":"approved-model",
                "content":{"type":"text","text":"approved answer"}
            })
        );
        assert_eq!(
            probe(&registry, json!({"systemPrompt":"refuse"})).await["reply"]["error"]["code"],
            -1
        );
    }
    source.shutdown().await;
    let requests = host.0.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let (role, sample) = &requests[0];
    assert_eq!(*role, resolve());
    assert_eq!(sample.tool, "probe");
    assert_eq!(sample.max_tokens.get(), 64);
    assert_eq!(
        sample.messages,
        vec![
            Message::User(vec!["first".into(), "second".into()]),
            Message::Assistant(vec!["earlier".into()]),
            Message::User(vec!["reply".into()])
        ]
    );
}

#[tokio::test]
async fn unsupported_content_context_tools_and_zero_limits_never_reach_a_role() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(LocalRole::default());
    let options = LegacyOptions::default().with_sampling(
        resolve(),
        NonZeroU32::new(64).unwrap(),
        Arc::<LocalRole>::clone(&host),
    );
    let source = Arc::new(
        McpSource::connect_legacy(endpoint(dir.path()), LIMIT, options)
            .await
            .unwrap(),
    );
    let registry = mount(&source).await;
    for params in [
        json!({"includeContext":"allServers"}),
        json!({"maxTokens":0}),
        json!({"tools":[]}),
        json!({"messages":[]}),
        json!({"messages":[{"role":"user","content":{"type":"image","mimeType":"image/png","data":"AAAA"}}]}),
    ] {
        let result = probe(&registry, params).await;
        assert_eq!(result["reply"]["error"]["code"], -32602, "{result}");
    }
    assert!(host.0.lock().unwrap().is_empty());
    source.shutdown().await;
}

#[derive(Default)]
struct Pending {
    started: Notify,
    dropped: Notify,
}

struct Completion<'a>(&'a Notify);

impl Drop for Completion<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait]
impl Sampler for Pending {
    async fn sample(&self, _: &Resolution, _: Sample) -> Option<String> {
        let _completion = Completion(&self.dropped);
        self.started.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancelling_a_tool_drops_the_nested_role_request() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Pending::default());
    let options = LegacyOptions::default().with_sampling(
        resolve(),
        NonZeroU32::new(10).unwrap(),
        Arc::<Pending>::clone(&host),
    );
    let source = Arc::new(
        McpSource::connect_legacy(endpoint(dir.path()), LIMIT, options)
            .await
            .unwrap(),
    );
    let registry = mount(&source).await;
    let token = CancellationToken::new();
    let ctx = ToolContext::new(test_operation_id(1)).with_cancellation(token.clone());
    let call = registry.try_call("mcp__old__probe", &ctx, json!({}));
    let stop = async {
        host.started.notified().await;
        token.cancel();
        host.dropped.notified().await;
    };
    let (result, ()) = timeout(LIMIT / 2, async { tokio::join!(call, stop) })
        .await
        .unwrap();
    assert!(matches!(result, Err(ToolError::Cancelled)));
    source.shutdown().await;
}
