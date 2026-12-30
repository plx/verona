//! Dynamic catalogue observations through a real MCP source and registry (#232).

#![cfg(test)]

use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use verona_mcp::{
    Endpoint, Lifecycle, McpSource,
    catalog::{CacheScope, Snapshot, deferred_names},
};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    registry::{ToolOrigin, ToolRegistry},
    source::{SourceTrust, SourceUpdate, ToolSource},
};
use verona_types::Millis;

const LIMIT: Duration = Duration::from_secs(10);

async fn connect(dir: &Path, mode: &str) -> Arc<McpSource> {
    let script = PathBuf::from(verona_testkit::package_path!("tests/fixtures/catalog.py"));
    let endpoint = Endpoint::Stdio {
        program: verona_testkit::checkout::python().into(),
        args: vec![script.into(), mode.into()],
        cwd: dir.to_owned(),
        secrets: verona_credentials::environment::SecretEnvironment::default(),
    };
    Arc::new(
        McpSource::connect(endpoint, Lifecycle::Auto, LIMIT)
            .await
            .expect("start inventory fixture"),
    )
}

fn reads(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("catalog-methods"))
        .expect("MCP log")
        .lines()
        .filter(|line| *line == "tools/list")
        .count()
}

#[tokio::test]
async fn complete_catalogues_expire_at_the_shortest_ttl_and_never_cross_connections() {
    for (mode, expected_ttl, scope) in [
        ("public", 30000, CacheScope::Public),
        ("private", 30000, CacheScope::Private),
        ("mixed", 30000, CacheScope::Private),
        ("expires", 5, CacheScope::Public),
        ("stale", 0, CacheScope::Public),
        ("legacy", 0, CacheScope::Private),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = connect(dir.path(), mode).await;
        let listing = source.list_with_snapshot().await.unwrap();
        let snapshot: Snapshot = serde_json::from_value(listing.snapshot.unwrap()).unwrap();
        assert_eq!(snapshot.ttl_ms, Millis::new(expected_ttl).unwrap());
        assert_eq!(snapshot.cache_scope, scope);
        assert_eq!(snapshot.offered, listing.tools);
        assert_eq!(reads(dir.path()), 2);
        std::fs::write(dir.path().join("catalog-changed"), "").unwrap();
        if mode == "expires" {
            tokio::time::sleep(Duration::from_millis(expected_ttl + 1)).await;
        }
        let fresh = source.list().await.unwrap();
        if expected_ttl == 0 || mode == "expires" {
            assert_eq!(reads(dir.path()), 4);
            assert_eq!(fresh[0].name.as_str(), "added");
        } else {
            assert_eq!(reads(dir.path()), 2);
            assert_eq!(fresh, listing.tools);
        }
        let second = connect(dir.path(), mode).await;
        assert_eq!(second.list().await.unwrap()[0].name.as_str(), "added");
        second.shutdown().await;
        source.restart().await.unwrap();
        assert_eq!(source.list().await.unwrap()[0].name.as_str(), "added");
        source.shutdown().await;
    }
}

#[tokio::test]
async fn notification_invalidates_fresh_pages_and_failed_refresh_preserves_the_snapshot() {
    for mode in ["public", "broken"] {
        let dir = tempfile::tempdir().unwrap();
        let source = connect(dir.path(), mode).await;
        let origin = ToolOrigin::mcp("notes".parse().unwrap());
        let mut registry = ToolRegistry::new();
        registry
            .attach_source(
                origin.clone(),
                SourceTrust::Untrusted,
                Arc::<McpSource>::clone(&source),
            )
            .await
            .unwrap();
        let original = registry.clone();
        let mut changed = source.subscribe().unwrap();
        registry
            .try_call(
                "mcp__notes__change",
                &ToolContext::new(test_operation_id(1)),
                json!({}),
            )
            .await
            .unwrap();
        tokio::time::timeout(LIMIT, changed.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(registry.pending_snapshots().next(), Some(&origin));
        let refreshed = registry.refresh_source(&origin).await;
        assert_eq!(reads(dir.path()), 4);
        assert!(!original.contains("mcp__notes__added"));
        if mode == "broken" {
            assert!(refreshed.is_err());
            assert_eq!(
                registry.source_snapshot(&origin),
                original.source_snapshot(&origin)
            );
            assert_eq!(registry.pending_snapshots().next(), Some(&origin));
        } else {
            assert_eq!(refreshed.unwrap(), SourceUpdate::Refreshed);
            assert_ne!(
                registry.source_snapshot(&origin),
                original.source_snapshot(&origin)
            );
            assert!(registry.contains("mcp__notes__added"));
            assert_eq!(registry.pending_snapshots().next(), None);
        }
        source.shutdown().await;
    }
}

// The fixture writes the change notification and the call's result in one
// write. On a single worker, Tokio polls the task awaiting the result before
// the other tasks that reading those frames woke, so a change recorded only
// by another task would still be missing when the call returns (#897).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[expect(clippy::disallowed_methods, reason = "the test awaits the call")]
async fn a_change_sent_before_a_result_is_pending_when_the_call_returns() {
    for mode in ["public", "legacy"] {
        let dir = tempfile::tempdir().unwrap();
        let source = connect(dir.path(), mode).await;
        let origin = ToolOrigin::mcp("notes".parse().unwrap());
        let mut registry = ToolRegistry::new();
        registry
            .attach_source(
                origin.clone(),
                SourceTrust::Untrusted,
                Arc::<McpSource>::clone(&source),
            )
            .await
            .unwrap();
        let pending = tokio::spawn(async move {
            registry
                .try_call(
                    "mcp__notes__change",
                    &ToolContext::new(test_operation_id(2)),
                    json!({}),
                )
                .await
                .unwrap();
            registry.pending_snapshots().next().cloned()
        })
        .await
        .unwrap();
        assert_eq!(pending, Some(origin), "{mode}");
        source.shutdown().await;
    }
}

#[tokio::test]
async fn large_servers_each_keep_their_own_deterministic_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    for name in ["z", "a"] {
        registry
            .attach_source(
                ToolOrigin::mcp(name.parse().unwrap()),
                SourceTrust::Untrusted,
                connect(dir.path(), "large").await,
            )
            .await
            .unwrap();
    }
    let deferred = deferred_names(&registry);
    for name in ["z", "a"] {
        let prefix = ToolOrigin::mcp(name.parse().unwrap()).prefix();
        let local: Vec<_> = registry
            .iter()
            .filter(|entry| entry.name().starts_with(&prefix))
            .collect();
        assert_eq!(local.len(), 73);
        assert!(
            local[..64]
                .iter()
                .all(|entry| !deferred.contains(entry.name()))
        );
        assert!(
            local[64..]
                .iter()
                .all(|entry| deferred.contains(entry.name()))
        );
    }
}
