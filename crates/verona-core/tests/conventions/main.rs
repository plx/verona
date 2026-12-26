//! Checks source conventions that clippy cannot see, because they span
//! crates or depend on names (#726).
//!
//! The test parses every Rust file under `crates/` with `syn` and walks each
//! crate's module tree from its roots ([`load`]). Code that only `tests/`,
//! `benches/` or `examples/` reach, code under `#[cfg(test)]`, and `#[test]`
//! functions are test code. A rule applies to production code only, unless
//! it says otherwise.
//!
//! # Rules
//!
//! Each rule's module states it, what it deliberately ignores, and what its
//! findings' subject and key are.
//!
//! - R0 ([`load`]): every `.rs` file under `crates/` parses and is reached
//!   from a crate root, and every separate project under `crates/` is on
//!   [`load::OUTSIDE_WORKSPACE`]. R0 has no baseline.
//! - R1 ([`rules::r1`], #727, #1031) checks that a field or parameter
//!   named for an id, such as `model` or `session_id`, holds the newtype.
//!   Each id has a public import and a glossary home. A finding is
//!   marked blocked if the caller cannot depend on the home crate.
//! - R2 ([`rules::r2`], #727, #1032): a field or parameter named `*_ms`,
//!   `*_millis`, `*_secs` or `*_seconds` is not an integer. Estimates,
//!   request caps and catalog limits keep their baseline or billed units.
//!   Other integers named `tokens` or `*_tokens` use `u64` or `NonZeroU64`.
//! - R5 ([`rules::r5`]): no id type, `macro_rules!` macro, or string
//!   constant with the same value is defined in two crates, and only
//!   `verona-testkit` defines a `TempDir`, in test code too.
//!   [`rules::migrations`] checks each staged alias, constant and forwarding
//!   function against its explicit uses, including tests (#1034). Retire
//!   the old path with the last use. A public compatibility exception
//!   needs one `R5.retire` entry in [`ALLOWED`] with its exact key and reason.
//! - R6 ([`rules::r6`], #727): a tuple struct keeps its fields private, and
//!   a type that derives `Debug` holds no secret in a string field or a
//!   collection of strings.
//! - R7 ([`rules::r7`]): an environment variable or a well-known file name
//!   is spelled as a string literal in one crate only. The configuration
//!   loader reserves each `VERONA_*` variable that Verona reads directly or
//!   sets for a child process (#1206).
//! - R8 ([`rules::r8`], #739, #1185): an error's `#[error("..")]` message
//!   does not interpolate the field that `source()` returns, which a printed
//!   error chain shows anyway, or another field that holds an error, which
//!   should be the source.
//! - R9 ([`rules::r9`], #1067) protects the checked logging facade. Check
//!   written backend uses, including tests, and exact Cargo declarations.
//! - R10 ([`rules::r10`], #790): a public function or a public trait's method
//!   in a library crate does not return a `Result` whose error is a string,
//!   also when a type alias hides it.
//! - R11 ([`rules::r11`], #909): only `verona-cli` builds a Tokio runtime with
//!   `runtime::Builder`, in test code too, except at reviewed sites.
//! - R12 ([`rules::r12`], #911): a crate's code names every dependency in the
//!   crate's manifest, and production code names those in `[dependencies]`.
//! - R13 ([`rules::r13`], #770): only `verona_instructions::config_root`
//!   makes a `ConfigRoot`.
//! - R14 ([`rules::r14`], #791): the error of a file, object-store or Git
//!   read is not dropped by `.ok()` or an `Err(_)` arm, unless a comment
//!   `// absent-ok: <reason>` at the site says why.
//! - `glossary` ([`rules::glossary`]): a public type with a row in the Types
//!   table of the root `GLOSSARY.md` is defined only in that row's files,
//!   and the table matches the code. Every backticked `crates/...` path in
//!   the root and crate glossaries exists (#986).
//!
//! A rule whose code starts with `~` is measured but never enforced,
//! because too many of its hits are false positives. The `report` test
//! prints every finding, those included:
//!
//! ```sh
//! just conventions-report
//! ```
//!
//! Each finding prints as `rule path:line: message`, with a `fix:` hint.
//!
//! # What every rule ignores
//!
//! - The separate projects on [`load::OUTSIDE_WORKSPACE`] and the Rust
//!   files that tests read as text, on [`load::SOURCE_DATA`]. They are not
//!   scanned, except that `R7.reserved` reads the variables that a shipped
//!   separate project names.
//! - Test code, except where a rule says otherwise.
//! - Meaning. The rules match names and literals, not resolved types: a
//!   `pub use` re-export is not a definition, and two types with different
//!   names for one concept are not found.
//! - The definition and glossary checks skip deprecated aliases. R5 reads
//!   them first and rejects deprecated re-exports.
//! - Literals in attributes (doc comments, serde renames, error messages)
//!   and inside `env!`, `option_env!`, `concat!` and `include_*`. R8 reads
//!   error messages as format strings, not as literals. R9 separately
//!   checks written paths inside macro arguments and attributes.
//!
//! # Logging changes
//!
//! Use `verona_log` for diagnostic events and spans, including late
//! updates. Keep deliberate answers and protocol frames on their existing
//! output paths. The plain `verona_log::log!` integration cannot reach a
//! scoped subscriber. Do not call expansion helpers or add backend imports.
//!
//! R9 identifies a written site by file, test or production ownership,
//! containing items and spelling. Changed arguments count as a new use.
//! A digest distinguishes token payloads without printing their contents.
//! Cargo supplies the package identity, kind, feature requests and target.
//! See the [inventory](logging.md) and [reviewed sites](rules/r9/infrastructure.rs).
//!
//! Run `just conventions-report` to review exact keys, including suspected
//! preformatting and unresolved receivers (`~R9.review`). Clippy handles
//! resolved names. The source pass reserves backend names and follows
//! simple aliases in one file. It cannot reconstruct arbitrary generated
//! code, infer every receiver or identify a value formatted upstream.
//! Review generated fixtures and projections independently.
//!
//! # Exceptions and the baseline
//!
//! Fix a finding rather than recording it. An exception that is meant to
//! stay goes in [`ALLOWED`] with its reason and exact positive count (#1030).
//! R9 lists its reviewed infrastructure separately in [`rules::r9::infrastructure`],
//! and R11 its reviewed sites in [`rules::r11`].
//! [`allowed`] passes all three lists through the same exception checks.
//! Take the rule, subject and key from `just conventions-report`. For R1
//! these identify one binding in one file, and for R7 one literal in one
//! crate. Line numbers can change. An extra occurrence fails, as does a
//! duplicate entry or a count that needs lowering. Remove an entry once
//! its last occurrence is gone. An invalid migration entry (`R5.migration`)
//! must be fixed. Only `R5.retire` permits a migration exception, for one
//! named public compatibility path with count 1.
//!
//! Debt that predates a rule is listed in `conventions.baseline`, next to
//! this file, which may only shrink ([`baseline`]). A new finding fails,
//! and so does a baseline line whose debt has been paid. After paying
//! debt, rewrite the baseline with
//!
//! ```sh
//! VERONA_UPDATE_CONVENTIONS_BASELINE=1 cargo test -p verona-core --test conventions
//! ```
//!
//! The update only lowers or removes lines and drops comments. It records
//! every finding only when the file is missing.
//!
//! ## Checking a change against its base (#1033)
//!
//! Fetch the base, then run `just conventions-diff origin/main`. Pull
//! requests and merge groups run the same comparison against their base
//! commits. Each rule, subject and key has its own count. Paying off one
//! key cannot cover another. Editing a rule grants no exception.
//!
//! For a real rename, replace the entire old key with a new key under
//! the same rule at the same count. For a new rule, identify each key
//! that already violated it on the base. Only a rule newly listed in
//! `conventions.rules` and absent from the base baseline qualifies.
//! A rule stays listed when its count reaches zero. Add one tab-separated
//! comment per new key after the last shrink, using the applicable form
//! below (`<tab>` stands for one tab).
//!
//! ```text
//! # rename<tab>#123<tab>reason<tab>rule<tab>subject<tab>key<tab>old subject<tab>old key
//! # introduce<tab>#123<tab>reason<tab>rule<tab>subject<tab>key
//! ```
//!
//! Cite the tracking issue and give the reason in the comment. Show the
//! original binding or the new rule's findings on the base in the PR.
//! Comments already on the base cannot authorize another change. No
//! annotation can increase the count for an existing key.
//!
//! # Adding a rule
//!
//! A rule is a module under `rules/`, called from [`rules::check`]. It reads
//! the facts that [`scan::file`] gathers from each parsed file, and its
//! tests run it on in-memory sources. Register its `<family>.<rule>` code
//! in `conventions.rules` and its family in [`FAMILIES`] with a test that
//! compares the family with the baseline. The baseline's format does not
//! depend on which rules exist.

#![cfg(test)]

mod baseline;
mod debt;
mod load;
#[path = "../workspace_layout/metadata.rs"]
mod metadata;
mod rules;
mod scan;

use std::collections::BTreeSet;
use std::sync::OnceLock;

use crate::debt::{FAMILIES, family};
use crate::load::Workspace;
use crate::rules::glossary::{self, Row};
use crate::rules::{Exception, Finding};

/// Exceptions that are meant to stay. Each key matches only its listed count.
const ALLOWED: &[Exception] = &[
    rmcp_session_id("impl Client::fn post_message.session_id"),
    rmcp_session_id("impl Client::fn post_message_with_max_sse_event_size.session_id"),
    rmcp_session_id("impl Client::fn post_message_with_response_limits.session_id"),
    rmcp_session_id("impl Client::fn delete_session.session_id"),
    rmcp_session_id("impl Client::fn get_stream.session_id"),
    rmcp_session_id("impl Client::fn get_stream_with_max_sse_event_size.session_id"),
    rmcp_wrapper_session_id("impl Client::fn post_message.session_id"),
    rmcp_wrapper_session_id("impl Client::fn post_message_with_max_sse_event_size.session_id"),
    rmcp_wrapper_session_id("impl Client::fn post_message_with_response_limits.session_id"),
    rmcp_wrapper_session_id("impl Client::fn delete_session.session_id"),
    rmcp_wrapper_session_id("impl Client::fn get_stream.session_id"),
    rmcp_wrapper_session_id("impl Client::fn get_stream_with_max_sse_event_size.session_id"),
    Exception {
        identity: (
            "R1.id",
            "crates/verona-store/src/catalog.rs",
            "fn apply_fact.event_id",
        ),
        count: 1,
        reason: "apply_fact copies StoredEvent.id verbatim from the journal into the links table",
    },
    Exception {
        identity: (
            "R1.id",
            "crates/verona-provider-anthropic/src/wire.rs",
            "struct ErrorResponse.request_id",
        ),
        count: 1,
        reason: "ErrorResponse mirrors the API's JSON, and map_status_error converts the id",
    },
    Exception {
        identity: ("R7.env", "XDG_CONFIG_HOME", "verona-checkpoint"),
        count: 1,
        reason: "git::command passes the operating-system variable through to Git",
    },
    Exception {
        identity: ("R7.env", "XDG_CONFIG_HOME", "verona-exec"),
        count: 1,
        reason: "login::probe passes the operating-system variable through to the login shell",
    },
    Exception {
        identity: ("R7.reserved", "VERONA_RECORD", "verona-testkit"),
        count: 1,
        reason: "a switch for tests, in a crate that only dev-dependencies name",
    },
    Exception {
        identity: ("R7.file", ".git", "verona-types"),
        count: 1,
        reason: "layout::GIT_MARKER names a checkout directory or linked worktree file",
    },
    Exception {
        identity: ("R7.file", ".git", "verona-config"),
        count: 1,
        reason: "normalize_origin_url strips a case-sensitive remote URL suffix",
    },
    Exception {
        identity: ("R7.file", "config.toml", "verona-config"),
        count: 3,
        reason: "PROJECT_FILE, USER_FILE and PERSONAL_FILE name distinct Verona settings layers",
    },
    Exception {
        identity: ("R7.file", "config.toml", "verona-instructions"),
        count: 1,
        reason: "Codex chooses its own user configuration filename",
    },
    Exception {
        identity: (
            "R13.config_root",
            "crates/verona-instructions/src/discover.rs",
            "fn config_root",
        ),
        count: 1,
        reason: "this function finds the config root for everyone else (#770)",
    },
    Exception {
        identity: (
            "R13.config_root",
            "crates/verona-testkit/src/checkout.rs",
            "fn config_root",
        ),
        count: 1,
        reason: "makes one of a test's own directory, in a crate that only dev-dependencies name",
    },
];

fn allowed() -> Vec<Exception> {
    ALLOWED
        .iter()
        .copied()
        .chain(rules::r9::infrastructure::reviewed())
        .chain(rules::r11::reviewed())
        .collect()
}

const fn rmcp_session_id(key: &'static str) -> Exception {
    rmcp_client_session_id("crates/verona-mcp/src/authorization/transport.rs", key)
}

const fn rmcp_wrapper_session_id(key: &'static str) -> Exception {
    rmcp_client_session_id("crates/verona-mcp/src/connection/client.rs", key)
}

const fn rmcp_client_session_id(file: &'static str, key: &'static str) -> Exception {
    Exception {
        identity: ("R1.id", file, key),
        count: 1,
        reason: "rmcp's StreamableHttpClient takes the MCP server's session id as Arc<str> \
                 or Option<Arc<str>>",
    }
}

/// The workspace, parsed once for every test in this file.
fn workspace() -> &'static Workspace {
    static WORKSPACE: OnceLock<Workspace> = OnceLock::new();
    WORKSPACE.get_or_init(load::workspace)
}

/// The glossary's Types table, or why it does not parse.
fn glossary_rows() -> &'static Result<Vec<Row>, Vec<String>> {
    static ROWS: OnceLock<Result<Vec<Row>, Vec<String>>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let path = load::workspace_root().join(glossary::PATH);
        let text = std::fs::read_to_string(&path).expect("read GLOSSARY.md");
        glossary::parse(&text)
    })
}

/// Check the exceptions once against the whole workspace. The glossary rule
/// runs only when its table parses.
fn results() -> &'static rules::Results {
    static RESULTS: OnceLock<rules::Results> = OnceLock::new();
    RESULTS.get_or_init(|| {
        let rows = glossary_rows().as_ref().ok().map(Vec::as_slice);
        rules::check(&workspace().facts, rows, &allowed())
    })
}

/// Every finding of every rule but R0, including the exceptions.
fn findings() -> &'static [Finding] {
    &results().findings
}

/// The baseline. With the update variable set, the first test to ask
/// rewrites the file and every test compares with the rewritten baseline,
/// so a new finding still fails.
fn baseline() -> &'static Result<baseline::Counts, String> {
    static BASELINE: OnceLock<Result<baseline::Counts, String>> = OnceLock::new();
    BASELINE.get_or_init(|| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(baseline::FILE);
        let old = match std::fs::read_to_string(&path) {
            Ok(text) => Some(baseline::parse(&text, FAMILIES).map_err(|e| e.join("\n"))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read {}: {e}", baseline::FILE)),
        };
        if !verona_testkit::env::flag(baseline::UPDATE_ENV) {
            return old.ok_or_else(|| {
                format!(
                    "{} is missing; run with {}=1 to record the current findings",
                    baseline::FILE,
                    baseline::UPDATE_ENV
                )
            });
        }
        // A file that does not parse, or a table that does not, would drop
        // its debt from the rewritten baseline.
        if !workspace().problems.is_empty() {
            return Err("fix the R0 findings before updating the baseline".to_owned());
        }
        if let Err(errors) = glossary_rows() {
            return Err(format!(
                "fix the glossary before updating the baseline:\n{}",
                errors.join("\n")
            ));
        }
        let new = baseline::shrink(&baseline::current(findings(), FAMILIES), old.as_ref());
        std::fs::write(&path, baseline::render(&new)).expect("write the baseline");
        Ok(new)
    })
}

/// Fails on a family's findings beyond the baseline, and on its baseline
/// lines whose debt has been paid.
fn check(family: &str) {
    let baseline = baseline().as_ref().unwrap_or_else(|e| panic!("{e}"));
    if let Err(message) = baseline::compare(family, findings(), baseline) {
        panic!("{message}");
    }
}

#[test]
fn logging_uses_the_checked_facade() {
    check("R9");
}

#[test]
fn every_source_file_parses_and_is_reached() {
    let problems = &workspace().problems;
    let shown: Vec<String> = problems.iter().map(ToString::to_string).collect();
    assert!(problems.is_empty(), "{}", shown.join("\n"));
    assert!(
        workspace().files > 600,
        "expected the whole workspace, found {} files",
        workspace().files
    );
}

#[test]
fn ids_are_held_in_their_newtypes() {
    check("R1");
}

#[test]
fn times_and_token_counts_have_their_types() {
    check("R2");
}

#[test]
fn definitions_are_not_repeated_across_crates() {
    check("R5");
}

#[test]
fn tuple_fields_are_private_and_debug_prints_no_secret() {
    check("R6");
}

#[test]
fn shared_names_are_spelled_out_in_one_crate() {
    check("R7");
}

#[test]
fn error_messages_leave_out_their_source() {
    check("R8");
}

#[test]
fn public_functions_return_typed_errors() {
    check("R10");
}

#[test]
fn only_the_cli_builds_a_tokio_runtime() {
    check("R11");
}

#[test]
fn every_dependency_is_named_by_the_code_it_serves() {
    check("R12");
}

#[test]
fn only_one_function_makes_a_config_root() {
    check("R13");
}

#[test]
fn a_failed_read_is_not_absence_without_a_reason() {
    check("R14");
}

#[test]
fn glossary_types_are_defined_in_their_rows_files() {
    check("glossary");
}

#[test]
fn the_glossary_types_table_matches_the_code() {
    let rows = glossary_rows()
        .as_ref()
        .unwrap_or_else(|errors| panic!("the Types table does not parse:\n{}", errors.join("\n")));
    let root = load::workspace_root();
    let problems = glossary::stale(rows, &workspace().facts, |path| root.join(path).is_file());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_glossaries_name_only_paths_that_exist() {
    let root = load::workspace_root();
    let mut files = vec![glossary::PATH.to_owned()];
    // A crate without words of its own has no glossary.
    files.extend(
        workspace()
            .facts
            .deps
            .keys()
            .map(|name| format!("crates/{name}/{}", glossary::PATH))
            .filter(|file| root.join(file).is_file()),
    );
    assert!(files.len() > 1, "found no crate glossary");
    let mut problems = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(root.join(file)).expect("read a glossary");
        problems.extend(glossary::missing_paths(file, &text, |path| {
            root.join(path).exists()
        }));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_rule_belongs_to_an_enforced_family() {
    let mut registered = BTreeSet::new();
    for code in debt::RULES.lines() {
        assert!(
            FAMILIES.contains(&family(code)) && registered.insert(code),
            "unknown family or duplicate rule in conventions.rules for {code}"
        );
    }
    let unchecked: BTreeSet<&str> = findings()
        .iter()
        .filter(|f| !f.rule.starts_with('~') && !registered.contains(f.rule))
        .map(|f| f.rule)
        .collect();
    assert!(
        unchecked.is_empty(),
        "register {unchecked:?} in conventions.rules and check its family with a test"
    );
}

#[test]
fn every_allowed_entry_excuses_a_finding() {
    let errors = &results().exception_errors;
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// Prints every finding, including those in test code, those that
/// [`ALLOWED`] excuses, and the measured `~` rules.
#[test]
#[ignore = "prints a report instead of checking"]
fn report() {
    let workspace = workspace();
    println!(
        "{} files, {} lines, {} R0 findings",
        workspace.files,
        workspace.lines,
        workspace.problems.len()
    );
    for problem in &workspace.problems {
        println!("{problem}");
    }
    if let Err(errors) = glossary_rows() {
        println!("the glossary's Types table does not parse:");
        for error in errors {
            println!("  {error}");
        }
    }
    let mut per_rule: std::collections::BTreeMap<&str, [usize; 3]> =
        std::collections::BTreeMap::new();
    for finding in findings() {
        let column = if finding.allowed.is_some() {
            2
        } else {
            usize::from(finding.test)
        };
        per_rule.entry(finding.rule).or_default()[column] += 1;
    }
    println!("rule: production, test, allowed");
    for (rule, [production, test, allowed]) in &per_rule {
        println!("  {rule}: {production}, {test}, {allowed}");
    }
    let blocked = findings()
        .iter()
        .filter(|f| f.enforced() && rules::r1::is_blocked(f))
        .count();
    println!("R1.id findings marked blocked: {blocked}");
    let lines = baseline::current(findings(), FAMILIES).len();
    println!("baseline lines for the current findings: {lines}");
    for finding in findings() {
        let mut notes = Vec::new();
        if finding.test {
            notes.push("test code".to_owned());
        }
        if let Some(reason) = finding.allowed {
            notes.push(format!("allowed: {reason}"));
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(" [{}]", notes.join("; "))
        };
        println!("{finding}{notes}");
        println!("    subject: {} key: {}", finding.subject, finding.key);
    }
}
