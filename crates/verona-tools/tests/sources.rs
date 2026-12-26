//! Tool source lifecycle and dispatch through the public registry (#172).

#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::sync::watch;
use verona_model::id::{IdGen, OperationId, SequentialIdGen};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    source::{SourceError, SourceTrust, SourceUpdate, ToolSource},
    tool::{ToolDefinition, ToolVariant},
};

struct Remote {
    catalog: Mutex<Vec<String>>,
    changes: watch::Receiver<()>,
    label: &'static str,
}

impl Remote {
    fn new(label: &'static str, names: &[&str]) -> (Arc<Self>, watch::Sender<()>) {
        let (sender, changes) = watch::channel(());
        let source = Self {
            catalog: Mutex::new(names.iter().map(ToString::to_string).collect()),
            changes,
            label,
        };
        (Arc::new(source), sender)
    }
}

#[async_trait]
impl ToolSource for Remote {
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        Ok(self
            .catalog
            .lock()
            .expect("catalog")
            .iter()
            .map(|name| {
                let mut d = ToolDefinition::new(name, self.label, json!({"type":"object"}));
                d.meta = ToolMeta::read_only();
                d.variants.insert(
                    "gpt".parse().expect("family"),
                    ToolVariant {
                        description: format!("{} search", self.label),
                        input_schema: json!({"type":"object"}),
                    },
                );
                d
            })
            .collect())
    }
    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        Some(self.changes.clone())
    }
    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(format!(
            "{} {name} {} {args}",
            self.label,
            ctx.operation_id()
        )))
    }
}

#[tokio::test]
async fn qualified_names_dispatch_to_the_correct_session_source_and_preserve_host_trust() {
    let mut registry = ToolRegistry::new();
    let (plugin, _ptx) = Remote::new("plugin", &["search"]);
    let (client, ctx) = Remote::new("client", &["search"]);
    let first = ToolOrigin::extension("plugin");
    let second = ToolOrigin::mcp("client");
    registry
        .attach_source(first.clone(), SourceTrust::Trusted, plugin)
        .await
        .expect("plugin");
    registry
        .attach_source(second.clone(), SourceTrust::Untrusted, client)
        .await
        .expect("client");
    let operation: OperationId = SequentialIdGen::new().next_id();
    let context = ToolContext::new(operation);
    for (name, expected, trust) in [
        ("plugin__search", "plugin", SourceTrust::Trusted),
        ("mcp__client__search", "client", SourceTrust::Untrusted),
    ] {
        let entry = registry.get(name).expect("registered");
        assert_eq!(
            entry.definition().variants[&"gpt".parse().expect("family")].description,
            format!("{expected} search")
        );
        assert_eq!(entry.trust(), trust);
        assert_eq!(entry.meta().read_only, trust == SourceTrust::Trusted);
        assert_eq!(
            registry.call(name, &context, json!(12)).await.joined_text(),
            format!("{expected} search {operation} 12")
        );
    }
    drop(ctx);
    assert_eq!(
        registry.refresh_source(&second).await.expect("refresh"),
        SourceUpdate::Disconnected
    );
    assert!(
        registry
            .call("mcp__client__search", &context, Value::Null)
            .await
            .is_error
    );
    assert!(registry.contains("plugin__search"));
    assert!(registry.detach_source(&first));
    assert_eq!(registry.source_origins().count(), 0);
}

#[tokio::test]
async fn invalid_refresh_is_atomic_and_retried_without_another_notification() {
    let mut registry = ToolRegistry::new();
    let (source, tx) = Remote::new("plugin", &["before"]);
    let origin = ToolOrigin::extension("plugin");
    registry
        .attach_source(
            origin.clone(),
            SourceTrust::Trusted,
            Arc::<Remote>::clone(&source),
        )
        .await
        .expect("attach");
    *source.catalog.lock().expect("catalog") = vec!["after".into(), "after".into()];
    tx.send(()).expect("connected");
    assert!(registry.refresh_source(&origin).await.is_err());
    assert_eq!(registry.names().collect::<Vec<_>>(), ["plugin__before"]);
    *source.catalog.lock().expect("catalog") = vec!["after".into()];
    assert_eq!(
        registry.refresh_source(&origin).await.expect("retry"),
        SourceUpdate::Refreshed
    );
    assert_eq!(registry.names().collect::<Vec<_>>(), ["plugin__after"]);
    assert_eq!(
        registry.refresh_source(&origin).await.expect("idle"),
        SourceUpdate::Unchanged
    );
}

#[tokio::test]
async fn empty_sources_reserve_their_origin_and_untrusted_sources_need_a_namespace() {
    let mut registry = ToolRegistry::new();
    let (source, _tx) = Remote::new("empty", &[]);
    assert!(matches!(
        registry
            .attach_source(
                ToolOrigin::Builtin,
                SourceTrust::Untrusted,
                Arc::<Remote>::clone(&source)
            )
            .await,
        Err(SourceError::NamespaceRequired)
    ));
    assert!(
        registry
            .attach_source(
                ToolOrigin::extension(""),
                SourceTrust::Trusted,
                Arc::<Remote>::clone(&source)
            )
            .await
            .is_err()
    );
    let origin = ToolOrigin::extension("empty");
    registry
        .attach_source(
            origin.clone(),
            SourceTrust::Untrusted,
            Arc::<Remote>::clone(&source),
        )
        .await
        .expect("empty is valid");
    assert!(matches!(
        registry
            .attach_source(
                origin.clone(),
                SourceTrust::Trusted,
                Arc::<Remote>::clone(&source)
            )
            .await,
        Err(SourceError::Attached(_))
    ));
    assert!(registry.detach_source(&origin));
    assert_eq!(registry.source_origins().count(), 0);
    registry
        .attach_source(origin, SourceTrust::Untrusted, source)
        .await
        .expect("can reconnect");
}

proptest! {
    #[test]
    fn incremental_source_catalog_matches_a_fresh_set_of_qualified_names(
        snapshots in prop::collection::vec(prop::collection::btree_set("[a-z]{1,5}",0..5),1..8),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        runtime.block_on(async {
            let mut registry = ToolRegistry::new();
            let (source, tx) = Remote::new("dynamic", &[]);
            let origin = ToolOrigin::mcp("dynamic");
            registry.attach_source(origin.clone(),SourceTrust::Untrusted,Arc::<Remote>::clone(&source)).await.expect("attach");
            for names in snapshots {
                *source.catalog.lock().expect("catalog") = names.iter().cloned().collect();
                tx.send(()).expect("notify");
                registry.refresh_source(&origin).await.expect("refresh");
                let actual: BTreeSet<_> = registry.names().map(str::to_owned).collect();
                let expected = names.iter().map(|n| origin.qualify(n)).collect::<BTreeSet<_>>();
                prop_assert_eq!(actual, expected);
            }
            Ok(())
        })?;
    }
}

struct Racing {
    tx: watch::Sender<()>,
    lists: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ToolSource for Racing {
    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        Some(self.tx.subscribe())
    }
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        use std::sync::atomic::Ordering;
        let round = self.lists.fetch_add(1, Ordering::Relaxed);
        if round < 2 {
            self.tx.send_replace(());
        }
        Ok(vec![ToolDefinition::new(
            format!("v{round}"),
            "racing",
            json!({}),
        )])
    }
    async fn call(&self, _: &str, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text("ok"))
    }
}

#[tokio::test]
async fn notifications_racing_with_initial_and_subsequent_listing_survive() {
    let mut registry = ToolRegistry::new();
    let (tx, _) = watch::channel(());
    let source = Arc::new(Racing {
        tx,
        lists: 0.into(),
    });
    let origin = ToolOrigin::mcp("race");
    registry
        .attach_source(origin.clone(), SourceTrust::Untrusted, source)
        .await
        .expect("mount");
    for round in 1..=2 {
        assert_eq!(
            registry.refresh_source(&origin).await.expect("refresh"),
            SourceUpdate::Refreshed
        );
        assert!(registry.contains(&format!("mcp__race__v{round}")));
    }
    assert_eq!(
        registry.refresh_source(&origin).await.expect("idle"),
        SourceUpdate::Unchanged
    );
}

#[tokio::test]
async fn an_attached_source_cannot_replace_an_independent_tool() {
    let (static_source, _tx) = Remote::new("local", &["first"]);
    let mut local = ToolRegistry::new();
    local
        .attach_source(ToolOrigin::Builtin, SourceTrust::Trusted, static_source)
        .await
        .expect("local");
    let first = Arc::clone(local.get("first").expect("installed").tool());

    let origin = ToolOrigin::extension("local");
    let mut registry = ToolRegistry::new();
    registry
        .register(origin.clone(), first)
        .expect("separate entry");
    let (source, tx) = Remote::new("other", &["second"]);
    registry
        .attach_source(
            origin.clone(),
            SourceTrust::Trusted,
            Arc::<Remote>::clone(&source),
        )
        .await
        .expect("mount");
    *source.catalog.lock().expect("catalog") = vec!["first".into()];
    tx.send(()).expect("notify");
    assert!(registry.refresh_source(&origin).await.is_err());
    assert_eq!(
        registry.names().collect::<Vec<_>>(),
        ["local__first", "local__second"]
    );
    assert!(registry.detach_source(&origin));
    assert_eq!(registry.names().collect::<Vec<_>>(), ["local__first"]);

    let fixed = ToolOrigin::mcp("fixed");
    registry
        .attach_source(fixed.clone(), SourceTrust::Trusted, Arc::new(local))
        .await
        .expect("fixed registry as a source");
    assert_eq!(
        registry.refresh_source(&fixed).await.expect("fixed"),
        SourceUpdate::Unchanged
    );
    let operation: OperationId = SequentialIdGen::new().next_id();
    assert_eq!(
        registry
            .call(
                "mcp__fixed__first",
                &ToolContext::new(operation),
                Value::Null
            )
            .await
            .joined_text(),
        format!("local first {operation} null")
    );
}
