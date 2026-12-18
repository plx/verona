//! R1 (#727): an id is held in its newtype, not in a string.
//!
//! In production code:
//!
//! - `R1.id`: a field or parameter named for an id in [`IDS`], such as
//!   `model` or `session_id`, is a string ([`crate::rules::is_string`]):
//!   `String`, `&str`, `&String`, `Box<str>`, `Arc<str>`, `Rc<str>`,
//!   `Cow<str>` or `impl Into<String>`, also inside `Option`.
//!
//! The newtype's home is the **Defined in** file of its row in the
//! glossary's Types table, or of the macro row whose macro generates it, as
//! `define_id!` generates `SessionId`. Without a row, the home is on
//! [`HOMES`]. The hint names the type's path in its home.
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

/// How every hint ends: a name such as `provider` can mean another concept,
/// such as a binding namespace, which the glossary names differently.
const OTHER_CONCEPT: &str = "; if it means another concept, use the name GLOSSARY.md gives it";

/// Field and parameter names that hold an id, and the id's newtype.
const IDS: &[(&str, &str)] = &[
    ("provider", "ProviderId"),
    ("provider_id", "ProviderId"),
    ("model", "ModelId"),
    ("model_id", "ModelId"),
    ("session_id", "SessionId"),
    ("call_id", "ToolCallId"),
    ("tool_call_id", "ToolCallId"),
    ("tool_use_id", "ToolCallId"),
];

/// Where each newtype on [`IDS`] is defined, for a newtype that has no row
/// in the glossary's Types table.
const HOMES: &[(&str, &str)] = &[
    ("ProviderId", "crates/verona-catalog/src/model.rs"),
    ("ModelId", "crates/verona-catalog/src/model.rs"),
    ("SessionId", "crates/verona-model/src/id.rs"),
    ("ToolCallId", "crates/verona-protocol/src/event.rs"),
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

/// Where a newtype is defined: its home file and its row, if it has one.
struct Home<'a> {
    file: &'a str,
    row: Option<&'a Row>,
}

impl Home<'_> {
    fn krate(&self) -> &str {
        crate_of(self.file)
    }

    /// The issues that the row plans, such as ` (#759)`, or nothing.
    fn planned(&self) -> String {
        match self.row {
            Some(row) if !row.planned.is_empty() => format!(" ({})", row.planned.join(", ")),
            _ => String::new(),
        }
    }
}

pub(crate) fn check(facts: &Facts, table: Option<&[Row]>, out: &mut Vec<Finding>) {
    for binding in &facts.bindings {
        if binding.test || binding.binds == Binds::TupleField || !is_string(&binding.ty) {
            continue;
        }
        let Some(&(_, newtype)) = IDS.iter().find(|(name, _)| *name == binding.name) else {
            continue;
        };
        let home = home(facts, table, newtype);
        let path = rust_path(home.file, newtype);
        let krate = binding.krate.as_str();
        let home_crate = home.krate();
        let direct = krate == home_crate
            || facts
                .deps
                .get(krate)
                .is_some_and(|deps| deps.contains(home_crate));
        let (blocked, hint) = if direct {
            (
                None,
                format!("use {path}, and convert where a string enters"),
            )
        } else if let Some(reason) = cannot_depend(facts, krate, home_crate) {
            (
                Some(reason),
                format!(
                    "{path} has to move down first, to a crate that {krate} can depend on{}",
                    home.planned()
                ),
            )
        } else if home_crate == TYPES_CRATE {
            (
                None,
                format!("use {path}, adding {home_crate} to the dependencies of {krate}"),
            )
        } else {
            (
                None,
                format!(
                    "use {path}, adding {home_crate} to the dependencies of {krate}, or move the \
                     type down to {TYPES_CRATE} first{}",
                    home.planned()
                ),
            )
        };
        let blocked = blocked.map_or_else(String::new, |reason| format!(" {BLOCKED}{reason})"));
        let hint = format!("{hint}{OTHER_CONCEPT}");
        out.push(Finding {
            rule: RULE,
            path: binding.path.clone(),
            line: binding.line,
            test: false,
            subject: binding.path.clone(),
            key: binding.key(),
            message: format!(
                "{} `{}: {}` in `{}` is named for a {newtype} but holds a string{blocked}",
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

/// The newtype's home: from its row in the Types table, or from [`HOMES`].
fn home<'a>(facts: &Facts, table: Option<&'a [Row]>, newtype: &str) -> Home<'a> {
    if let Some(row) = table.and_then(|rows| glossary::row_for(rows, facts, newtype)) {
        return Home {
            file: &row.home,
            row: Some(row),
        };
    }
    let file = HOMES
        .iter()
        .find(|(name, _)| *name == newtype)
        .map_or("", |(_, file)| file);
    Home { file, row: None }
}

/// The crate whose directory holds a file.
fn crate_of(file: &str) -> &str {
    file.strip_prefix("crates/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
}

/// The path of a type defined in a file, such as
/// `verona_catalog::model::ModelId` for `crates/verona-catalog/src/model.rs`.
fn rust_path(file: &str, name: &str) -> String {
    let rest = file.strip_prefix("crates/").unwrap_or(file);
    let (krate, module) = rest.split_once("/src/").unwrap_or((rest, ""));
    let module = module.strip_suffix(".rs").unwrap_or(module);
    let mut parts: Vec<&str> = module.split('/').collect();
    if matches!(parts.as_slice(), ["lib" | "main"]) || parts.last() == Some(&"mod") {
        parts.pop();
    }
    let krate = krate.replace('-', "_");
    std::iter::once(krate.as_str())
        .chain(parts.into_iter().filter(|p| !p.is_empty()))
        .chain(std::iter::once(name))
        .collect::<Vec<_>>()
        .join("::")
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
    use super::{HOMES, IDS, is_blocked, rust_path};
    use crate::rules::glossary::parse;
    use crate::rules::{Finding, assert_none, enforced, enforced_in, run};
    use crate::scan::Facts;

    /// The crates as they depend on each other today, in part.
    fn facts(sources: &[(&str, &str, &str)]) -> Facts {
        let mut facts = Facts::from_sources(sources);
        let edges: [(&str, &[&str]); 4] = [
            ("verona-catalog", &["verona-model", "verona-provider"]),
            ("verona-provider", &["verona-content"]),
            ("verona-roles", &["verona-catalog"]),
            ("verona-model", &["verona-content"]),
        ];
        for (krate, deps) in edges {
            let deps = deps.iter().map(|d| (*d).to_owned()).collect();
            facts.deps.insert(krate.to_owned(), deps);
        }
        facts
    }

    fn shown(findings: &[Finding]) -> Vec<(&str, &str, &str, bool)> {
        findings
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str(), is_blocked(f)))
            .collect()
    }

    #[test]
    fn an_id_held_as_a_string_is_reported() {
        let code = "pub struct Request {\n    pub model: String,\n    pub session_id: Option<&'static str>,\n}\nimpl Request {\n    pub fn new(provider: impl Into<String>, call_id: std::borrow::Cow<'_, str>) {}\n}\n";
        let found = enforced(&facts(&[(
            "verona-roles",
            "crates/verona-roles/src/a.rs",
            code,
        )]));
        let file = "crates/verona-roles/src/a.rs";
        assert_eq!(
            shown(&found),
            [
                ("R1.id", file, "struct Request.model", false),
                ("R1.id", file, "struct Request.session_id", false),
                ("R1.id", file, "impl Request::fn new.provider", false),
                ("R1.id", file, "impl Request::fn new.call_id", false),
            ]
        );
        assert_eq!(
            found[0].message,
            "field `model: String` in `struct Request` is named for a ModelId but holds a string"
        );
        assert_eq!(
            found[0].hint,
            "use verona_catalog::model::ModelId, and convert where a string enters; if it means \
             another concept, use the name GLOSSARY.md gives it"
        );
        assert!(
            found[1].hint.starts_with(
                "use verona_model::id::SessionId, adding verona-model to the dependencies of \
                 verona-roles, or move the type down to verona-types first;"
            ),
            "{}",
            found[1]
        );
    }

    #[test]
    fn an_id_in_its_newtype_or_under_another_name_is_not_reported() {
        let code = "pub struct Request {\n    pub model: ModelId,\n    pub models: Vec<String>,\n    pub model_name: String,\n    pub provider: Option<ProviderId>,\n}\nfn f(model: &ModelId, session_id: SessionId, call_id: u64) {}\n#[cfg(test)]\nmod tests {\n    fn f(model: &str) {}\n}\n";
        assert_none(&enforced_in(&[(
            "verona-roles",
            "crates/verona-roles/src/a.rs",
            code,
        )]));
    }

    #[test]
    fn an_id_in_a_crate_that_cannot_depend_on_its_home_is_blocked() {
        let provider = (
            "verona-provider",
            "crates/verona-provider/src/request.rs",
            "pub struct Request {\n    pub model: String,\n}\n",
        );
        let content = (
            "verona-content",
            "crates/verona-content/src/block.rs",
            "pub struct Block {\n    pub tool_use_id: String,\n}\n",
        );
        let found = enforced(&facts(&[provider, content]));
        assert_eq!(
            shown(&found),
            [
                (
                    "R1.id",
                    "crates/verona-content/src/block.rs",
                    "struct Block.tool_use_id",
                    true
                ),
                (
                    "R1.id",
                    "crates/verona-provider/src/request.rs",
                    "struct Request.model",
                    true
                ),
            ]
        );
        assert!(
            found[0]
                .message
                .ends_with("(blocked: the dependency rules in AGENTS.md do not let verona-content depend on verona-protocol)"),
            "{}",
            found[0]
        );
        assert!(
            found[1].message.ends_with(
                "(blocked: verona-provider cannot depend on verona-catalog, which depends on verona-provider)"
            ),
            "{}",
            found[1]
        );
        assert!(
            found[1].hint.starts_with(
                "verona_catalog::model::ModelId has to move down first, to a crate that \
                 verona-provider can depend on;"
            ),
            "{}",
            found[1]
        );
    }

    #[test]
    fn the_home_comes_from_the_glossary_row_and_the_key_does_not_change_when_it_moves() {
        let header = "## Types\n\n| Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |\n| --- | --- | --- | --- | --- | --- |\n";
        let provider = (
            "verona-provider",
            "crates/verona-provider/src/request.rs",
            "pub struct Request {\n    pub model: String,\n}\n",
        );
        let in_catalog = format!(
            "{header}| Model id | `ModelId` | `crates/verona-catalog/src/model.rs` |  |  | #759 |\n"
        );
        let in_types = format!(
            "{header}| Model id | `ModelId` | `crates/verona-types/src/model.rs` |  |  |  |\n"
        );
        let facts = facts(&[provider]);
        let mut found = Vec::new();
        for table in [in_catalog, in_types] {
            let rows = parse(&table).expect("table parses");
            let finding = run(&facts, Some(&rows))
                .into_iter()
                .find(|f| f.rule == "R1.id")
                .expect("an R1 finding");
            found.push(finding);
        }
        assert!(is_blocked(&found[0]), "{}", found[0]);
        assert!(
            found[0].hint.contains("can depend on (#759);"),
            "{}",
            found[0]
        );
        assert!(!is_blocked(&found[1]), "{}", found[1]);
        assert!(
            found[1].hint.starts_with(
                "use verona_types::model::ModelId, adding verona-types to the dependencies of \
                 verona-provider;"
            ),
            "{}",
            found[1]
        );
        assert_eq!(
            (&found[0].rule, &found[0].subject, &found[0].key),
            (&found[1].rule, &found[1].subject, &found[1].key)
        );
    }

    #[test]
    fn a_macro_row_gives_the_home_of_the_ids_it_generates() {
        let table = "## Types\n\n| Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |\n| --- | --- | --- | --- | --- | --- |\n| Generated ids | `define_id!` | `crates/verona-model/src/ids.rs` |  |  |  |\n";
        let rows = parse(table).expect("table parses");
        let model = (
            "verona-model",
            "crates/verona-model/src/ids.rs",
            "macro_rules! define_id {\n    ($name:ident) => { pub struct $name(u128); };\n}\ndefine_id!(SessionId);\n",
        );
        let store = (
            "verona-store",
            "crates/verona-store/src/journal.rs",
            "pub fn append(session_id: &str) {}\n",
        );
        let found: Vec<Finding> = run(&facts(&[model, store]), Some(&rows))
            .into_iter()
            .filter(|f| f.rule == "R1.id")
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0]
                .hint
                .starts_with("use verona_model::ids::SessionId"),
            "{}",
            found[0]
        );
    }

    #[test]
    fn every_id_newtype_has_a_home_without_the_glossary() {
        for (name, newtype) in IDS {
            assert!(
                HOMES.iter().any(|(home, _)| home == newtype),
                "`{name}` names {newtype}, which is not on HOMES"
            );
        }
    }

    #[test]
    fn a_home_file_gives_the_type_path() {
        assert_eq!(
            rust_path("crates/verona-catalog/src/model.rs", "ModelId"),
            "verona_catalog::model::ModelId"
        );
        assert_eq!(
            rust_path("crates/verona-types/src/lib.rs", "ModelId"),
            "verona_types::ModelId"
        );
        assert_eq!(
            rust_path("crates/verona-model/src/id/mod.rs", "SessionId"),
            "verona_model::id::SessionId"
        );
    }
}
