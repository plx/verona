//! The glossary check (#726): the Types table in the root `GLOSSARY.md`
//! says where each shared type is defined.
//!
//! [`parse`] reads the table in the format that `GLOSSARY.md` states above
//! it: the first table after the `## Types` heading, one row per line with
//! six cells (concept, type, defined in, allowed mirrors, text form, planned
//! change). The type cell holds one name in backticks: a type, a macro
//! (ending in `!`), or `String` or `&str` for a concept with no type of its
//! own yet.
//!
//! - `glossary.home`: a public type in production code whose name has a row
//!   is defined only in that row's **Defined in** file or one of its
//!   **Allowed mirrors**. When two rows share the name, each row's files
//!   may define it. A macro row stands for every type that the macro's calls
//!   in its **Defined in** file generate. The subject is the type, and the
//!   key is the file.
//!
//! [`stale`] fails the test, with no baseline, when the table cannot go on
//! describing the code: it does not parse, a file it names does not exist,
//! a row's file (its **Defined in** file or a mirror) no longer defines its
//! type, or a macro row's file no longer calls the macro. A `String` or
//! `&str` row is checked only for its file.
//!
//! [`missing_paths`] does the same for a backticked `crates/...` path
//! anywhere in the root or a crate's `GLOSSARY.md` that names no file or
//! directory (#986). It skips a pattern: a path with a `*`, or with a
//! placeholder such as `crates/<crate>/GLOSSARY.md`.

use std::collections::BTreeMap;

use crate::rules::Finding;
use crate::scan::Facts;

/// The glossary, from the workspace root. A crate's own glossary has the same
/// name in the crate's directory.
pub(crate) const PATH: &str = "GLOSSARY.md";

/// The heading the table follows.
const HEADING: &str = "## Types";

/// The table's header row.
const COLUMNS: [&str; 6] = [
    "Concept",
    "Type",
    "Defined in",
    "Allowed mirrors",
    "Text form",
    "Planned change",
];

/// Type cells that mean the concept has no type of its own yet.
const NO_TYPE: &[&str] = &["String", "&str"];

/// What a row's type cell names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Named {
    /// A type, such as `ModelId`.
    Type(String),
    /// A macro that generates types, such as `define_id`, without its `!`.
    Macro(String),
    /// `String` or `&str`: the concept has no type of its own yet.
    NoType(String),
}

/// One row of the Types table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    /// The row's line in `GLOSSARY.md`.
    pub(crate) line: usize,
    pub(crate) concept: String,
    pub(crate) named: Named,
    /// The **Defined in** file.
    pub(crate) home: String,
    /// The **Allowed mirrors**: each file and its reason.
    pub(crate) mirrors: Vec<(String, String)>,
    /// The **Planned change** issues, such as `#759`.
    pub(crate) planned: Vec<String>,
}

impl Row {
    /// The files that may define the row's type.
    fn files(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.home.as_str()).chain(self.mirrors.iter().map(|(p, _)| p.as_str()))
    }
}

/// Reads the Types table. Each error names the line it is on.
pub(crate) fn parse(text: &str) -> Result<Vec<Row>, Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(heading) = lines.iter().position(|l| l.trim_end() == HEADING) else {
        return Err(vec![format!("{PATH}: no `{HEADING}` heading")]);
    };
    let Some(start) = (heading + 1..lines.len()).find(|&i| lines[i].starts_with('|')) else {
        return Err(vec![format!("{PATH}: no table after `{HEADING}`")]);
    };
    let mut errors = Vec::new();
    let mut rows = Vec::new();
    let table = lines[start..]
        .iter()
        .take_while(|l| l.starts_with('|'))
        .enumerate();
    for (offset, text) in table {
        let line = start + offset + 1;
        let at = |problem: String| format!("{PATH}:{line}: {problem}");
        let Some(cells) = cells(text) else {
            errors.push(at("a row starts and ends with `|`".to_owned()));
            continue;
        };
        if cells.len() != COLUMNS.len() {
            errors.push(at(format!(
                "a row has {} cells, not {}",
                cells.len(),
                COLUMNS.len()
            )));
            continue;
        }
        match offset {
            0 if cells != COLUMNS => {
                errors.push(at(format!("the header row is not {COLUMNS:?}")));
            }
            1 if !cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':'))) =>
            {
                errors.push(at("the second row is not a separator row".to_owned()));
            }
            0 | 1 => {}
            _ => match row(line, &cells) {
                Ok(row) => rows.push(row),
                Err(problem) => errors.push(at(problem)),
            },
        }
    }
    if rows.is_empty() && errors.is_empty() {
        errors.push(format!("{PATH}:{}: the table has no rows", start + 1));
    }
    if errors.is_empty() {
        Ok(rows)
    } else {
        Err(errors)
    }
}

/// The trimmed cells of a table line, or `None` if it does not end in `|`.
fn cells(line: &str) -> Option<Vec<&str>> {
    let inner = line.trim_end().strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(str::trim).collect())
}

/// The text inside one pair of backticks.
fn code(cell: &str) -> Option<&str> {
    let inner = cell.strip_prefix('`')?.strip_suffix('`')?;
    (!inner.is_empty() && !inner.contains('`')).then_some(inner)
}

fn row(line: usize, cells: &[&str]) -> Result<Row, String> {
    let [concept, ty, home, mirrors, _text_form, planned] = cells else {
        return Err("a row needs six cells".to_owned());
    };
    if concept.is_empty() {
        return Err("the Concept cell is empty".to_owned());
    }
    let ty = code(ty).ok_or("the Type cell is not one name in backticks")?;
    let named = if NO_TYPE.contains(&ty) {
        Named::NoType(ty.to_owned())
    } else {
        let (name, is_macro) = ty.strip_suffix('!').map_or((ty, false), |n| (n, true));
        let identifier = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !identifier {
            return Err(format!(
                "the Type cell `{ty}` is not a name without a module path or generic parameters"
            ));
        }
        if is_macro {
            Named::Macro(name.to_owned())
        } else {
            Named::Type(name.to_owned())
        }
    };
    let home = code(home).ok_or("the Defined in cell is not one path in backticks")?;
    let mut parsed = Vec::new();
    if !mirrors.is_empty() {
        for entry in mirrors.split("; ") {
            parsed.push(mirror(entry).ok_or_else(|| {
                format!(
                    "the mirror `{entry}` is not a path in backticks and a reason in parentheses"
                )
            })?);
        }
    }
    let mut issues = Vec::new();
    if !planned.is_empty() {
        for issue in planned.split(", ") {
            let number = issue.strip_prefix('#').unwrap_or("");
            if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!(
                    "the Planned change `{issue}` is not an issue number such as #759"
                ));
            }
            issues.push(issue.to_owned());
        }
    }
    Ok(Row {
        line,
        concept: (*concept).to_owned(),
        named,
        home: home.to_owned(),
        mirrors: parsed,
        planned: issues,
    })
}

/// The first row for the type `name`: a row that names it, or a macro row
/// whose macro's calls in its **Defined in** file generate it.
pub(crate) fn row_for<'a>(rows: &'a [Row], facts: &Facts, name: &str) -> Option<&'a Row> {
    rows.iter().find(|row| match &row.named {
        Named::Type(named) => named == name,
        Named::Macro(macro_name) => generated(facts, &row.home, macro_name).contains(&name),
        Named::NoType(_) => false,
    })
}

/// `` `path` (reason) ``, where the reason holds no parentheses or
/// semicolons.
fn mirror(entry: &str) -> Option<(String, String)> {
    let rest = entry.strip_prefix('`')?;
    let (path, rest) = rest.split_once('`')?;
    let reason = rest.trim_start().strip_prefix('(')?.strip_suffix(')')?;
    let plain = !reason.is_empty() && !reason.contains(['(', ')', ';']);
    (!path.is_empty() && plain).then(|| (path.to_owned(), reason.to_owned()))
}

/// Whether `path` defines a type named `name` in production code, by hand
/// or through a macro.
fn defines(facts: &Facts, path: &str, name: &str) -> bool {
    facts
        .defs
        .iter()
        .any(|d| d.path == path && d.name == name && d.kind.is_type() && !d.test)
}

/// The names of the types that calls to `macro_name` in `path` generate.
fn generated<'a>(facts: &'a Facts, path: &str, macro_name: &str) -> Vec<&'a str> {
    facts
        .defs
        .iter()
        .filter(|d| d.path == path && !d.test && d.generated_by.as_deref() == Some(macro_name))
        .map(|d| d.name.as_str())
        .collect()
}

/// Where the table no longer matches the code. `exists` says whether a
/// path from the workspace root is a file.
pub(crate) fn stale(rows: &[Row], facts: &Facts, exists: impl Fn(&str) -> bool) -> Vec<String> {
    let mut problems = Vec::new();
    for row in rows {
        let at = format!("{PATH}:{}", row.line);
        for file in row.files() {
            if !exists(file) {
                problems.push(format!("{at}: `{file}` does not exist"));
                continue;
            }
            let problem = match &row.named {
                Named::NoType(_) => None,
                Named::Type(name) => {
                    (!defines(facts, file, name)).then(|| format!("no longer defines `{name}`"))
                }
                Named::Macro(name) => generated(facts, file, name)
                    .is_empty()
                    .then(|| format!("no longer calls `{name}!`")),
            };
            if let Some(problem) = problem {
                problems.push(format!("{at}: `{file}` {problem}; update the row"));
            }
        }
    }
    problems
}

/// The backticked `crates/...` paths in the glossary `file` that do not
/// exist. `exists` says whether a path from the workspace root is a file or
/// a directory.
pub(crate) fn missing_paths(file: &str, text: &str, exists: impl Fn(&str) -> bool) -> Vec<String> {
    let mut problems = Vec::new();
    for (tick, _) in text.match_indices("`crates/") {
        let Some((path, _)) = text[tick + 1..].split_once('`') else {
            continue;
        };
        if path.contains(['*', '<']) || exists(path) {
            continue;
        }
        let line = text[..tick].matches('\n').count() + 1;
        problems.push(format!("{file}:{line}: `{path}` does not exist"));
    }
    problems
}

/// Reports public types defined outside their rows' files.
pub(crate) fn check(rows: &[Row], facts: &Facts, out: &mut Vec<Finding>) {
    let mut by_name: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        match &row.named {
            Named::Type(name) => by_name.entry(name).or_default().push(row),
            Named::Macro(name) => {
                for generated in generated(facts, &row.home, name) {
                    by_name.entry(generated).or_default().push(row);
                }
            }
            Named::NoType(_) => {}
        }
    }
    for def in &facts.defs {
        if !def.kind.is_type() || !def.public || def.test {
            continue;
        }
        let Some(rows) = by_name.get(def.name.as_str()) else {
            continue;
        };
        if rows.iter().any(|row| row.files().any(|f| f == def.path)) {
            continue;
        }
        let homes: Vec<String> = rows
            .iter()
            .map(|row| format!("{} in `{}`", row.concept, row.home))
            .collect();
        out.push(Finding {
            rule: "glossary.home",
            path: def.path.clone(),
            line: def.line,
            test: false,
            subject: def.name.clone(),
            key: def.path.clone(),
            message: format!(
                "`{}` is defined here, but the glossary's Types table defines it as {}",
                def.name,
                homes.join("; and as ")
            ),
            hint: format!(
                "use the type from its row's file; if this is a different concept or a mirror, \
                 add it to the Types table in {PATH}"
            ),
            allowed: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Named, Row, check, missing_paths, parse, stale};
    use crate::rules::{Finding, assert_none};
    use crate::scan::Facts;

    const HEADER: &str = "## Types\n\nIntro.\n\n\
        | Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |\n\
        | --- | --- | --- | --- | --- | --- |\n";

    fn table(rows: &str) -> String {
        format!("# Glossary\n\n{HEADER}{rows}\nAfter the table.\n")
    }

    fn findings(rows: &[Row], sources: &[(&str, &str, &str)]) -> Vec<Finding> {
        let facts = Facts::from_sources(sources);
        let mut out = Vec::new();
        check(rows, &facts, &mut out);
        out
    }

    const MODEL_ID: &str = "| Model id | `ModelId` | `crates/verona-catalog/src/model.rs` | \
        `crates/verona-roles/src/prefs.rs` (duplicate, removed by #759) | any string | #759 |\n";

    #[test]
    fn the_table_parses_in_the_format_the_glossary_states() {
        let ids = "| Generated ids | `define_id!` | `crates/verona-model/src/id.rs` |  | `ses_` and hex |  |\n";
        let adapter = "| Adapter id | `String` | `crates/verona-provider/src/adapter.rs` |  | such as `anthropic` | #731, #785 |\n";
        let rows = parse(&table(&format!("{MODEL_ID}{ids}{adapter}"))).expect("table parses");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].line, 9);
        assert_eq!(rows[0].named, Named::Type("ModelId".to_owned()));
        assert_eq!(rows[0].home, "crates/verona-catalog/src/model.rs");
        assert_eq!(
            rows[0].mirrors,
            [(
                "crates/verona-roles/src/prefs.rs".to_owned(),
                "duplicate, removed by #759".to_owned()
            )]
        );
        assert_eq!(rows[0].planned, ["#759"]);
        assert_eq!(rows[1].named, Named::Macro("define_id".to_owned()));
        assert_eq!(rows[1].planned, Vec::<String>::new());
        assert_eq!(rows[2].named, Named::NoType("String".to_owned()));
        assert_eq!(rows[2].planned, ["#731", "#785"]);
    }

    #[test]
    fn a_malformed_table_does_not_parse() {
        let bad_rows = [
            "| Model id | `ModelId` | `a.rs` |  | text |\n",
            "| Model id | ModelId | `a.rs` |  |  |  |\n",
            "| Model id | `verona_catalog::ModelId` | `a.rs` |  |  |  |\n",
            "| Model id | `ModelId` | `a.rs` | `b.rs` |  |  |\n",
            "| Model id | `ModelId` | `a.rs` | `b.rs` (a (nested) reason) |  |  |\n",
            "| Model id | `ModelId` | `a.rs` |  |  | 759 |\n",
            "|  | `ModelId` | `a.rs` |  |  |  |\n",
        ];
        for bad in bad_rows {
            let errors = parse(&table(bad)).expect_err(bad);
            assert!(errors[0].starts_with("GLOSSARY.md:9: "), "{errors:?}");
        }
        assert!(parse("# Glossary\n\n## Terms\n").is_err());
        assert!(
            parse(&format!(
                "## Types\n\n{}",
                HEADER.replace("Concept", "Idea")
            ))
            .is_err()
        );
    }

    #[test]
    fn a_public_type_outside_its_rows_files_is_reported() {
        let rows = parse(&table(MODEL_ID)).expect("table parses");
        let catalog = (
            "verona-catalog",
            "crates/verona-catalog/src/model.rs",
            "pub struct ModelId(String);",
        );
        let roles = (
            "verona-roles",
            "crates/verona-roles/src/prefs.rs",
            "pub struct ModelId(String);",
        );
        let provider = (
            "verona-provider",
            "crates/verona-provider/src/request.rs",
            "pub struct ModelId(String);",
        );
        assert_none(&findings(&rows, &[catalog, roles]));

        let found = findings(&rows, &[catalog, roles, provider]);
        let shown: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str()))
            .collect();
        assert_eq!(
            shown,
            [(
                "glossary.home",
                "ModelId",
                "crates/verona-provider/src/request.rs"
            )]
        );
        assert!(
            found[0]
                .message
                .contains("Model id in `crates/verona-catalog/src/model.rs`"),
            "{}",
            found[0]
        );

        let private = (
            "verona-provider",
            "crates/verona-provider/src/request.rs",
            "pub(crate) struct ModelId(String);\n#[cfg(test)]\nmod tests {\n    pub struct ModelId;\n}\n",
        );
        assert_none(&findings(&rows, &[catalog, roles, private]));
    }

    #[test]
    fn a_macro_row_covers_the_types_its_calls_generate() {
        let ids = "| Generated ids | `define_id!` | `crates/verona-model/src/id.rs` |  |  |  |\n";
        let rows = parse(&table(ids)).expect("table parses");
        let model = (
            "verona-model",
            "crates/verona-model/src/id.rs",
            "macro_rules! define_id {\n    ($name:ident) => { pub struct $name(u128); };\n}\ndefine_id!(SessionId);\n",
        );
        let wire = (
            "verona-protocol",
            "crates/verona-protocol/src/wire.rs",
            "pub struct SessionId(String);\npub struct Other;",
        );
        let found = findings(&rows, &[model, wire]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].subject, "SessionId");
        assert_eq!(found[0].path, "crates/verona-protocol/src/wire.rs");
    }

    #[test]
    fn a_row_that_no_longer_matches_the_code_is_stale() {
        let rows = parse(&table(MODEL_ID)).expect("table parses");
        let catalog = (
            "verona-catalog",
            "crates/verona-catalog/src/model.rs",
            "pub struct ModelId(String);",
        );
        let roles = (
            "verona-roles",
            "crates/verona-roles/src/prefs.rs",
            "pub struct ProviderId(String);",
        );
        let facts = Facts::from_sources(&[catalog, roles]);
        assert_eq!(
            stale(&rows, &facts, |_| true),
            [
                "GLOSSARY.md:9: `crates/verona-roles/src/prefs.rs` no longer defines `ModelId`; update the row"
            ]
        );
        assert_eq!(
            stale(&rows, &facts, |p| p != "crates/verona-catalog/src/model.rs"),
            [
                "GLOSSARY.md:9: `crates/verona-catalog/src/model.rs` does not exist",
                "GLOSSARY.md:9: `crates/verona-roles/src/prefs.rs` no longer defines `ModelId`; update the row",
            ]
        );

        let ids = "| Generated ids | `define_id!` | `crates/verona-model/src/id.rs` |  |  |  |\n";
        let rows = parse(&table(ids)).expect("table parses");
        let model = (
            "verona-model",
            "crates/verona-model/src/id.rs",
            "pub struct SessionId(u128);",
        );
        let facts = Facts::from_sources(&[model]);
        assert_eq!(
            stale(&rows, &facts, |_| true),
            [
                "GLOSSARY.md:9: `crates/verona-model/src/id.rs` no longer calls `define_id!`; update the row"
            ]
        );
    }

    #[test]
    fn a_path_in_prose_that_does_not_exist_is_reported_with_its_line() {
        let text = "# Glossary\n\n- **Outcome**: a case's result (`Outcome`,\n  \
            `crates/verona-decision/src/eval/mod.rs`), and `crates/verona-exec/src/process.rs`.\n\
            - The wire (`crates/verona-protocol/bindings/`, `src/wire.rs`).\n";
        assert_eq!(
            missing_paths("crates/verona-decision/GLOSSARY.md", text, |path| path
                != "crates/verona-decision/src/eval/mod.rs"),
            [
                "crates/verona-decision/GLOSSARY.md:4: `crates/verona-decision/src/eval/mod.rs` does not exist"
            ]
        );
        // `src/wire.rs` does not start at the workspace root, so it is not checked.
        assert_eq!(
            missing_paths("GLOSSARY.md", text, |_| false),
            [
                "GLOSSARY.md:4: `crates/verona-decision/src/eval/mod.rs` does not exist",
                "GLOSSARY.md:4: `crates/verona-exec/src/process.rs` does not exist",
                "GLOSSARY.md:5: `crates/verona-protocol/bindings/` does not exist",
            ]
        );
    }

    #[test]
    fn a_placeholder_or_a_glob_is_not_a_path() {
        for pattern in [
            "crates/<crate>/GLOSSARY.md",
            "crates/verona-sandbox/src/proxy*",
            "crates/*/src/lib.rs",
        ] {
            let text = format!("A crate's own words (`{pattern}`).\n");
            assert_eq!(
                missing_paths("GLOSSARY.md", &text, |_| false),
                Vec::<String>::new(),
                "{pattern}"
            );
        }
    }
}
