//! Group observed invocation counters and catalog token costs across sessions (#264).

use std::collections::{BTreeMap, btree_map::Entry};

use serde::Serialize;
use verona_catalog::{
    model::Catalog,
    usage::{SessionUsage, UsageTotals},
};
use verona_model::id::{ProjectId, SessionId};
use verona_types::{ModelId, ProviderId, RoleId};

/// Recorded usage for one project and each of its sessions.
#[derive(Debug, Default, Serialize)]
pub struct ProjectUsage {
    /// All invocations in the project's sessions.
    pub total: UsageTotals,
    /// Totals per session, including sessions with zero dispatched invocations.
    pub sessions: BTreeMap<SessionId, UsageTotals>,
}

/// A snapshot of the supplied sessions. Identity maps are sorted for stable
/// output. Models and sessions belong to their provider and project respectively.
#[derive(Debug, Default, Serialize)]
pub struct UsageReport {
    /// Totals for all included invocations.
    pub total: UsageTotals,
    /// Totals per project and session.
    pub projects: BTreeMap<ProjectId, ProjectUsage>,
    /// Totals per recorded role across projects.
    pub roles: BTreeMap<RoleId, UsageTotals>,
    /// Totals per provider registration key across projects.
    pub providers: BTreeMap<ProviderId, UsageTotals>,
    /// Totals per provider and responding model across projects.
    pub models: BTreeMap<ProviderId, BTreeMap<ModelId, UsageTotals>>,
}

/// The report already contains this session under the same project.
#[derive(Debug, thiserror::Error)]
#[error("session {session} in project {project} was supplied twice")]
pub struct DuplicateSession {
    project: ProjectId,
    session: SessionId,
}

impl UsageReport {
    /// Includes one session at its observed journal frontier. All dimensions
    /// use the catalog's same normalized counters and pricing rules.
    ///
    /// # Errors
    ///
    /// A duplicate project/session pair leaves every total unchanged.
    pub fn add_session(
        &mut self,
        project: &ProjectId,
        session: SessionId,
        usage: &SessionUsage,
        catalog: &Catalog,
    ) -> Result<(), DuplicateSession> {
        let project_usage = self.projects.entry(project.clone()).or_default();
        let Entry::Vacant(row) = project_usage.sessions.entry(session) else {
            return Err(DuplicateSession {
                project: project.clone(),
                session,
            });
        };
        let session_total = row.insert(UsageTotals::default());
        for invocation in usage.invocations.values() {
            let role = self.roles.entry(invocation.role.clone()).or_default();
            let provider = self
                .providers
                .entry(invocation.provider.clone())
                .or_default();
            let model = self
                .models
                .entry(invocation.provider.clone())
                .or_default()
                .entry(invocation.model.clone())
                .or_default();
            for total in [
                &mut self.total,
                &mut project_usage.total,
                &mut *session_total,
                role,
                provider,
                model,
            ] {
                total.add(invocation, catalog);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;
    use verona_catalog::{snapshot::from_models_dev_value, usage::InvocationUsage};
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_provider::event::Usage;
    use verona_types::BilledTokens;

    fn catalog() -> Catalog {
        let model =
            json!({"limit":{"context":1000,"output":200},"cost":{"input":2.0,"output":3.0}});
        from_models_dev_value(
            json!({"a":{"models":{"shared":model}},"b":{"models":{"shared":model}}}),
            None,
        )
        .unwrap()
    }

    fn invocation(provider: &str, model: &str, role: &str, input: u64) -> InvocationUsage {
        InvocationUsage {
            role: role.into(),
            provider: provider.into(),
            model: model.into(),
            usage: Usage {
                input_tokens: Some(BilledTokens::new(input)),
                output_tokens: Some(BilledTokens::new(4)),
                reasoning_tokens: Some(BilledTokens::new(2)),
                ..Usage::default()
            },
        }
    }

    #[test]
    fn identities_are_scoped_and_unpriced_invocations_affect_only_their_groups() {
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let catalog = catalog();
        let first = SessionUsage {
            invocations: [
                (ids.next_id(), invocation("a", "shared", "main", 1_000_000)),
                (ids.next_id(), invocation("b", "shared", "summary", 500_000)),
            ]
            .into(),
        };
        let second = SessionUsage {
            invocations: [(ids.next_id(), invocation("a", "unknown", "main", 200_000))].into(),
        };
        let mut report = UsageReport::default();
        report
            .add_session(&"one".into(), session, &first, &catalog)
            .unwrap();
        report
            .add_session(&"two".into(), session, &second, &catalog)
            .unwrap();
        let empty = ids.next_id();
        report
            .add_session(&"one".into(), empty, &SessionUsage::default(), &catalog)
            .unwrap();
        let snapshot = serde_json::to_value(&report).unwrap();
        assert!(
            report
                .add_session(&"two".into(), session, &first, &catalog)
                .is_err()
        );
        assert_eq!(serde_json::to_value(&report).unwrap(), snapshot);
        assert_eq!(report.total.invocations, 3);
        assert_eq!(report.total.cost_usd, None);
        assert_eq!(report.projects["one"].total, first.total(&catalog));
        assert_eq!(
            report.projects["two"].sessions[&session],
            second.total(&catalog)
        );
        assert_eq!(
            report.projects["one"].sessions[&empty],
            UsageTotals::default()
        );
        assert_eq!(report.roles["summary"], report.providers["b"]);
        assert_eq!(report.roles["main"].cost_usd, None);
        assert_eq!(report.models["a"]["shared"].input_tokens, 1_000_000);
        assert_eq!(report.models["b"]["shared"].input_tokens, 500_000);
        assert!(report.models["b"]["shared"].cost_usd.is_some());
    }

    #[test]
    fn the_json_report_names_a_project_by_its_bare_id() {
        let session: SessionId = SequentialIdGen::new().next_id();
        let mut report = UsageReport::default();
        for project in ["verona-691889fcb8e66f2b", "Verona-691889fcb8e66f2b"] {
            report
                .add_session(
                    &project.into(),
                    session,
                    &SessionUsage::default(),
                    &Catalog::default(),
                )
                .unwrap();
        }
        let none = r#"{"invocations":0,"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"reasoning_tokens":0,"cost_usd":0.0}"#;
        assert_eq!(
            serde_json::to_string(&report).unwrap(),
            format!(
                r#"{{"total":{none},"projects":{{"Verona-691889fcb8e66f2b":{{"total":{none},"sessions":{{"{session}":{none}}}}},"verona-691889fcb8e66f2b":{{"total":{none},"sessions":{{"{session}":{none}}}}}}},"roles":{{}},"providers":{{}},"models":{{}}}}"#
            )
        );
        let error = report
            .add_session(
                &"verona-691889fcb8e66f2b".into(),
                session,
                &SessionUsage::default(),
                &Catalog::default(),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("session {session} in project verona-691889fcb8e66f2b was supplied twice")
        );
    }

    proptest! {
        #[test]
        fn every_dimension_partitions_the_observed_usage(
            records in prop::collection::vec((any::<bool>(), 0_usize..4, any::<bool>(), any::<bool>(), 0_u64..100_000), 0..64)
        ) {
            let ids = SequentialIdGen::new();
            let sessions: [SessionId;4] = std::array::from_fn(|_| ids.next_id());
            let mut data = BTreeMap::<(&str, SessionId), SessionUsage>::new();
            let input: u128 = records.iter().map(|r| u128::from(r.4)).sum();
            for &(project, session, provider, role, count) in &records {
                data.entry((if project {"one"} else {"two"}, sessions[session])).or_default()
                    .invocations.insert(ids.next_id(), invocation(if provider {"a"} else {"b"}, "shared", if role {"main"} else {"summary"}, count));
            }
            let catalog = catalog();
            let mut report = UsageReport::default();
            for ((project, id), usage) in data {
                report.add_session(&project.into(), id, &usage, &catalog).unwrap();
            }
            let output = records.len() as u128 * 4;
            let reasoning = records.len() as u128 * 2;
            let expected_cost: f64 = records.iter().map(|r| (2.0 * f64::from(u32::try_from(r.4).unwrap()) + 12.0) / 1_000_000.0).sum();
            let dimensions: [Vec<&UsageTotals>;6] = [
                vec![&report.total],
                report.projects.values().map(|p| &p.total).collect(),
                report.projects.values().flat_map(|p| p.sessions.values()).collect(),
                report.providers.values().collect(),
                report.roles.values().collect(),
                report.models.values().flat_map(BTreeMap::values).collect(),
            ];
            for groups in dimensions {
                prop_assert_eq!(groups.iter().map(|g| g.invocations).sum::<usize>(), records.len());
                prop_assert_eq!(groups.iter().map(|g| g.input_tokens).sum::<u128>(), input);
                prop_assert_eq!(groups.iter().map(|g| g.output_tokens).sum::<u128>(), output);
                prop_assert_eq!(groups.iter().map(|g| g.reasoning_tokens).sum::<u128>(), reasoning);
                let cost: f64 = groups.iter().map(|g| g.cost_usd.unwrap().get()).sum();
                prop_assert!((cost - expected_cost).abs() < 1e-9);
            }
        }
    }
}
