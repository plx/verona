//! R1 (#727, #1031) checks that an id is held in its newtype.
//!
//! In production code:
//!
//! - `R1.id`: a field or parameter named for an id in [`IDS`], such as
//!   `model` or `session_id`, is a string ([`crate::rules::is_string`]):
//!   `String`, `&str`, `&String`, `Box<str>`, `Arc<str>`, `Rc<str>`,
//!   `Cow<str>` or `impl Into<String>`, also inside `Option`.
//!
//! [`IDS`] lists exact names and public imports. For example, `role_id`
//! and `event_id` are ids. A generic `role` and an SSE `last_event_id`
//! have other meanings. [`crate::ALLOWED`] enumerates the foreign rmcp
//! session parameters, the raw journal column copied into the catalog and
//! the request id in Anthropic's error wire struct.
//!
//! The glossary's Types table gives the definition file for ownership and
//! dependency checks. A macro row covers the ids generated in that file,
//! such as `define_id!`'s `SessionId`. The file may be a private module.
//! The compiler checks the public imports separately.
//!
//! A finding is marked blocked when its crate cannot depend on the home
//! crate: the home crate depends on it, or a rule in [`may_depend`] forbids
//! it. Its hint then says that the type has to move down first, as the
//! issues in its row's **Planned change** column move it to
//! `verona-types`. A blocked finding has the same subject and key as a
//! fixable one, so the baseline does not change when a type moves.
//!
//! The subject is the file, and the key is the field's or parameter's
//! item-scoped name, such as `impl Catalog::fn get.model`.

use std::collections::BTreeSet;

use crate::rules::glossary::{self, Row};
use crate::rules::{Finding, is_string};
use crate::scan::{Binds, Facts};

/// The rule's code.
const RULE: &str = "R1.id";

/// What a blocked finding's message says.
const BLOCKED: &str = "(blocked: ";

/// The crate for shared vocabulary, which every crate may depend on.
const TYPES_CRATE: &str = "verona-types";

/// One spelling may stand for a different concept, such as a binding
/// namespace called `provider`.
const OTHER_CONCEPT: &str = ". For a different concept, use the name in GLOSSARY.md";

struct Id {
    import: &'static str,
    names: &'static [&'static str],
}

/// Compile the exact import used in the diagnostic.
macro_rules! id {
    ($path:path => $($name:literal),+) => {{
        use $path as ImportedId;
        const _: Option<ImportedId> = None;
        Id {
            import: stringify!($path),
            names: &[$($name),+],
        }
    }};
}

const IDS: &[Id] = &[
    id!(verona_types::ProjectId => "project_id"),
    id!(verona_types::ProviderId => "provider", "provider_id"),
    id!(verona_types::ModelId => "model", "model_id"),
    id!(verona_types::RoleId => "role_id"),
    id!(verona_types::ToolCallId => "call_id", "tool_call_id", "tool_use_id"),
    id!(verona_types::ServerToolCallId => "server_tool_call_id"),
    id!(verona_types::ProviderRequestId => "request_id"),
    id!(verona_model::id::SessionId => "session_id"),
    id!(verona_model::id::OperationId => "operation_id"),
    id!(verona_model::id::EventId => "event_id"),
];

/// Which workspace crates a crate may depend on, for the crates that the
/// dependency rules in `AGENTS.md` restrict (`tests/workspace_layout.rs`
/// checks them).
const MAY_DEPEND_ON: &[(&str, &[&str])] = &[
    ("verona-types", &[]),
    ("verona-model", &["verona-content", "verona-types"]),
    ("verona-content", &["verona-model", "verona-types"]),
];

/// Which crates may depend on a crate, for the crates that the dependency
/// rules restrict: leaf crates never depend on `verona-core`, and
/// `verona-cli` is the binary.
const MAY_BE_DEPENDED_ON_BY: &[(&str, &[&str])] =
    &[("verona-core", &["verona-cli"]), ("verona-cli", &[])];

/// Whether a finding of R1 is marked blocked.
pub(crate) fn is_blocked(finding: &Finding) -> bool {
    finding.rule == RULE && finding.message.contains(BLOCKED)
}

impl Id {
    fn newtype(&self) -> &'static str {
        self.import.rsplit("::").next().expect("id name")
    }

    fn home<'a>(&self, facts: &Facts, rows: &'a [Row]) -> Result<&'a Row, String> {
        let name = self.newtype();
        let row = glossary::row_for(rows, facts, name).ok_or_else(|| {
            format!("add a Types row for {name} or its generating macro to GLOSSARY.md")
        })?;
        let owner = crate_of(&row.home);
        let (krate, _) = self.import.split_once("::").expect("qualified id path");
        if krate.replace('_', "-") != owner {
            return Err(format!(
                "check the R1 import {} against {name}'s definition in {} (GLOSSARY.md:{})",
                self.import, row.home, row.line
            ));
        }
        Ok(row)
    }

    fn hint(&self, facts: &Facts, rows: &[Row], krate: &str) -> (Option<String>, String) {
        let row = match self.home(facts, rows) {
            Ok(row) => row,
            Err(problem) => return (None, problem),
        };
        let home = crate_of(&row.home);
        let path = self.import;
        let planned = if row.planned.is_empty() {
            String::new()
        } else {
            format!(" ({})", row.planned.join(", "))
        };
        let (blocked, hint) = if krate == home {
            let (_, local) = path.split_once("::").expect("qualified id path");
            (
                None,
                format!("use crate::{local}, and convert where a string enters"),
            )
        } else if facts
            .deps
            .get(krate)
            .is_some_and(|deps| deps.contains(home))
        {
            (
                None,
                format!("use {path}, and convert where a string enters"),
            )
        } else if let Some(reason) = cannot_depend(facts, krate, home) {
            (
                Some(reason),
                format!(
                    "{path} has to move down first, to a crate that {krate} can depend on{planned}"
                ),
            )
        } else if home == TYPES_CRATE {
            (
                None,
                format!("use {path}, adding {home} to the dependencies of {krate}"),
            )
        } else {
            (
                None,
                format!(
                    "use {path}, adding {home} to the dependencies of {krate}, or move the \
                     type down to {TYPES_CRATE} first{planned}"
                ),
            )
        };
        let hint = if self.newtype() == "ProviderId" {
            format!(
                "For a registration key, {hint}. For an adapter, binding namespace or returned item, use its own name and type"
            )
        } else {
            format!("{hint}{OTHER_CONCEPT}")
        };
        (blocked, hint)
    }
}

pub(crate) fn check(facts: &Facts, table: Option<&[Row]>, out: &mut Vec<Finding>) {
    for binding in &facts.bindings {
        if binding.test || binding.binds == Binds::TupleField || !is_string(&binding.ty) {
            continue;
        }
        let Some(id) = IDS
            .iter()
            .find(|id| id.names.contains(&binding.name.as_str()))
        else {
            continue;
        };
        let newtype = id.newtype();
        let (blocked, hint) = id.hint(facts, table.unwrap_or_default(), &binding.krate);
        let blocked = blocked.map_or_else(String::new, |reason| format!(" {BLOCKED}{reason})"));
        out.push(Finding {
            rule: RULE,
            path: binding.path.clone(),
            line: binding.line,
            test: false,
            subject: binding.path.clone(),
            key: binding.key(),
            message: format!(
                "{} `{}: {}` in `{}` is named for {newtype} but holds a string{blocked}",
                binding.what(),
                binding.name,
                binding.text,
                binding.scope
            ),
            hint,
            allowed: None,
        });
    }
}

/// The crate whose directory holds a file.
fn crate_of(file: &str) -> &str {
    file.strip_prefix("crates/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
}

/// Whether `from` depends on `to`, directly or not.
fn depends(facts: &Facts, from: &str, to: &str) -> bool {
    let mut stack = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(next) = stack.pop() {
        if !seen.insert(next) {
            continue;
        }
        for dep in facts.deps.get(next).into_iter().flatten() {
            if dep == to {
                return true;
            }
            stack.push(dep);
        }
    }
    false
}

/// Why `krate` cannot depend on `home`, or `None` if it may.
fn cannot_depend(facts: &Facts, krate: &str, home: &str) -> Option<String> {
    if !may_depend(krate, home) {
        return Some(format!(
            "the dependency rules in AGENTS.md do not let {krate} depend on {home}"
        ));
    }
    depends(facts, home, krate)
        .then(|| format!("{krate} cannot depend on {home}, which depends on {krate}"))
}

/// Whether the dependency rules in `AGENTS.md` let `krate` depend on
/// `home`: [`MAY_DEPEND_ON`] and [`MAY_BE_DEPENDED_ON_BY`].
fn may_depend(krate: &str, home: &str) -> bool {
    let allowed = |list: &[(&str, &[&str])], subject: &str, other: &str| {
        list.iter()
            .find(|(name, _)| *name == subject)
            .is_none_or(|(_, allowed)| allowed.contains(&other))
    };
    allowed(MAY_DEPEND_ON, krate, home) && allowed(MAY_BE_DEPENDED_ON_BY, home, krate)
}

#[cfg(test)]
mod tests {
    use super::{IDS, RULE, is_blocked};
    use crate::rules::glossary::{Row, parse};
    use crate::rules::{Finding, assert_none, enforced_in, run};
    use crate::scan::Facts;

    const MODEL: &str = "crates/verona-model/src/id.rs";
    const IDS_SOURCE: &str = "
        macro_rules! define_id {
            ($name:ident) => { pub struct $name(u128); };
        }
        define_id!(SessionId);
        define_id!(OperationId);
        define_id!(EventId);
    ";

    fn rows() -> Vec<Row> {
        parse(
            "## Types
| Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |
| --- | --- | --- | --- | --- | --- |
| Model | `ModelId` | `crates/verona-types/src/provider.rs` | | | |
| Provider | `ProviderId` | `crates/verona-types/src/provider.rs` | | | |
| Role | `RoleId` | `crates/verona-types/src/role.rs` | | | |
| Call | `ToolCallId` | `crates/verona-types/src/tool_call.rs` | | | |
| Server call | `ServerToolCallId` | `crates/verona-types/src/tool_call.rs` | | | |
| Request | `ProviderRequestId` | `crates/verona-types/src/provider.rs` | | | |
| Generated ids | `define_id!` | `crates/verona-model/src/id.rs` | | | #759 |
",
        )
        .expect("glossary fixture")
    }

    fn source_facts(source: (&str, &str, &str)) -> Facts {
        Facts::from_sources(&[("verona-model", MODEL, IDS_SOURCE), source])
    }

    fn findings(facts: &Facts, rows: &[Row]) -> Vec<Finding> {
        run(facts, Some(rows))
            .into_iter()
            .filter(|f| f.rule == RULE)
            .collect()
    }

    #[test]
    fn every_mapped_id_has_a_production_glossary_home_even_without_findings() {
        let rows = crate::glossary_rows().as_ref().expect("glossary parses");
        let errors: Vec<_> = IDS
            .iter()
            .filter_map(|id| id.home(&crate::workspace().facts, rows).err())
            .collect();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    #[test]
    fn the_public_import_can_differ_from_the_definition_module() {
        let file = "crates/verona-roles/src/a.rs";
        let mut facts = source_facts((
            "verona-roles",
            file,
            "
            pub struct Request {
                pub model: Option<String>,
                pub session_id: Option<&'static str>,
            }
            impl Request {
                pub fn new(provider: impl Into<String>, call_id: std::borrow::Cow<'_, str>) {}
            }",
        ));
        facts
            .deps
            .insert("verona-roles".into(), ["verona-types".into()].into());
        let found = findings(&facts, &rows());
        assert_eq!(
            found.iter().map(Finding::identity).collect::<Vec<_>>(),
            [
                ("R1.id", file, "struct Request.model"),
                ("R1.id", file, "struct Request.session_id"),
                ("R1.id", file, "impl Request::fn new.provider"),
                ("R1.id", file, "impl Request::fn new.call_id"),
            ]
        );
        assert!(found.iter().all(|f| !is_blocked(f)));
        assert!(
            found[0].message.contains("model: Option<String>"),
            "{}",
            found[0]
        );
        assert!(
            found[0].hint.starts_with("use verona_types::ModelId,"),
            "{}",
            found[0]
        );
        assert!(found[1].hint.starts_with(
            "use verona_model::id::SessionId, adding verona-model to the dependencies of verona-roles"
        ), "{}", found[1]);
        assert!(
            found[2]
                .hint
                .starts_with("For a registration key, use verona_types::ProviderId,"),
            "{}",
            found[2]
        );
        assert!(
            found[3].hint.starts_with("use verona_types::ToolCallId,"),
            "{}",
            found[3]
        );
    }

    #[test]
    fn only_exact_id_names_are_reported() {
        let file = "crates/verona-roles/src/a.rs";
        let facts = source_facts((
            "verona-roles",
            file,
            "
            struct Request {
                role: String,
                last_event_id: Option<String>,
                role_id: Option<String>,
                operation_id: String,
                server_tool_call_id: String,
                request_id: Option<&'static str>,
            }
            fn receive(event_id: &str) {}",
        ));
        let found = findings(&facts, &rows());
        let expected = [
            ("struct Request.role_id", "verona_types::RoleId"),
            (
                "struct Request.operation_id",
                "verona_model::id::OperationId",
            ),
            (
                "struct Request.server_tool_call_id",
                "verona_types::ServerToolCallId",
            ),
            (
                "struct Request.request_id",
                "verona_types::ProviderRequestId",
            ),
            ("fn receive.event_id", "verona_model::id::EventId"),
        ];
        assert_eq!(found.len(), expected.len(), "{found:?}");
        for (finding, (key, import)) in found.iter().zip(expected) {
            assert_eq!(finding.identity(), (RULE, file, key));
            assert!(
                finding.hint.starts_with(&format!("use {import},")),
                "{finding}"
            );
        }
        assert_none(&enforced_in(&[(
            "verona-roles",
            file,
            "
            struct Request {
                role: String, last_event_id: Option<String>,
                role_id: Option<RoleId>, operation_id: OperationId,
                server_tool_call_id: ServerToolCallId,
                request_id: Option<ProviderRequestId>, response_id: String,
                model: ModelId, models: Vec<String>, model_name: String,
                provider: Option<ProviderId>,
            }
            fn receive(event_id: &EventId, session_id: SessionId, call_id: u64) {}
            #[cfg(test)]
            mod tests { fn f(model: &str) {} }
        ",
        )]));
    }

    #[test]
    fn a_foreign_session_and_sse_cursor_do_not_excuse_an_event_id() {
        let file = "crates/verona-mcp/src/authorization/transport.rs";
        let facts = source_facts((
            "verona-mcp",
            file,
            "
            impl StreamableHttpClient for Client {
                fn get_stream(&self, session_id: Option<Arc<str>>, last_event_id: Option<String>) {}
            }
            struct Request { event_id: String }",
        ));
        let found = findings(&facts, &rows());
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].allowed.is_some_and(|r| r.contains("rmcp")));
        assert_eq!(found[1].identity(), (RULE, file, "struct Request.event_id"));
        assert!(found[1].enforced());
        assert!(found[1].hint.starts_with("use verona_model::id::EventId,"));
    }

    #[test]
    fn only_the_stored_event_column_is_excused_in_the_catalog() {
        let file = "crates/verona-store/src/catalog.rs";
        let facts = source_facts((
            "verona-store",
            file,
            "
            fn apply_fact(event_id: &str) {}
            struct Link { event_id: Option<String> }",
        ));
        let found = findings(&facts, &rows());
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].identity(), (RULE, file, "fn apply_fact.event_id"));
        assert!(
            found[0]
                .allowed
                .is_some_and(|r| r.contains("StoredEvent.id"))
        );
        assert_eq!(found[1].identity(), (RULE, file, "struct Link.event_id"));
        assert!(found[1].enforced());
        assert!(found[1].hint.starts_with("use verona_model::id::EventId,"));
    }

    #[test]
    fn a_missing_or_moved_home_names_the_glossary_repair() {
        let facts = source_facts((
            "verona-roles",
            "crates/verona-roles/src/a.rs",
            "struct Request { model: String }",
        ));
        let missing = findings(&facts, &[]);
        assert!(
            missing[0].hint.contains("Types row for ModelId"),
            "{}",
            missing[0]
        );
        assert!(missing[0].hint.contains("GLOSSARY.md"));
        let mut rows = rows();
        rows[0].home = "crates/other/src/lib.rs".into();
        let moved = findings(&facts, &rows);
        assert_eq!(moved[0].identity(), missing[0].identity());
        assert!(
            moved[0]
                .hint
                .contains("check the R1 import verona_types::ModelId")
        );
        assert!(moved[0].hint.contains("crates/other/src/lib.rs"));
    }

    #[test]
    fn a_test_only_macro_call_cannot_supply_the_glossary_home() {
        let facts = Facts::from_sources(&[
            (
                "verona-model",
                MODEL,
                &IDS_SOURCE.replace(
                    "define_id!(SessionId)",
                    "#[cfg(test)] define_id!(SessionId)",
                ),
            ),
            (
                "verona-store",
                "crates/verona-store/src/journal.rs",
                "fn append(session_id: &str) {}",
            ),
        ]);
        let found = findings(&facts, &rows());
        assert!(
            found[0].hint.contains("Types row for SessionId"),
            "{}",
            found[0]
        );
    }

    #[test]
    fn dependency_rules_and_cycles_block_an_import_without_changing_the_key() {
        let mut facts = source_facts((
            "verona-content",
            "crates/verona-content/src/block.rs",
            "struct Block { event_id: String }",
        ));
        let rows = rows();
        let unblocked = findings(&facts, &rows);
        assert!(!is_blocked(&unblocked[0]));
        facts
            .deps
            .insert("verona-model".into(), ["verona-content".into()].into());
        let cycle = findings(&facts, &rows);
        assert!(is_blocked(&cycle[0]));
        assert_eq!(unblocked[0].identity(), cycle[0].identity());
        assert!(cycle[0].message.ends_with(
            "(blocked: verona-content cannot depend on verona-model, which depends on verona-content)"
        ), "{}", cycle[0]);
        assert!(cycle[0].hint.starts_with(
            "verona_model::id::EventId has to move down first, to a crate that verona-content can depend on (#759)"
        ), "{}", cycle[0]);
        let restricted = source_facts((
            "verona-types",
            "crates/verona-types/src/lib.rs",
            "fn f(session_id: &str) {}",
        ));
        let found = findings(&restricted, &rows);
        assert!(is_blocked(&found[0]));
        assert!(found[0].message.ends_with(
            "(blocked: the dependency rules in AGENTS.md do not let verona-types depend on verona-model)"
        ), "{}", found[0]);
    }
}
