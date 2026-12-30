//! R11 (#909): only `verona-cli` builds a Tokio runtime.
//!
//! `R11.runtime`: no code, tests included, writes a path that ends in
//! `new_current_thread` or `new_multi_thread`, the two constructors of
//! `tokio::runtime::Builder`, except at a site in [`reviewed`]. A process
//! has one runtime, which `crates/verona-cli/src/runtime.rs` builds and stops
//! (#792). A test gets its runtime from `#[tokio::test]`.
//!
//! Clippy cannot hold this rule. `#[tokio::test]` and `#[tokio::main]` expand
//! to these constructors with spans in the caller's code, so a
//! `disallowed-methods` entry reports every use of the macros. This rule reads
//! the source as written, before any macro expands. `clippy.toml` bans
//! `Runtime::new`, the third way to build a runtime.
//!
//! The rule matches the last segment, so it also finds a `Builder` that a
//! `use` or a type alias renames, and it reads the bodies of macros such as
//! `proptest!`.
//!
//! The subject is the file. The key is `prod` or `test` and the items around
//! the call, such as `prod fn serve`, or `file` at the top of the file. A
//! function inside a macro such as `proptest!` is not one of those items.
//!
//! # Limits
//!
//! The rule does not see a runtime that a macro from another crate builds,
//! a constructor written as `<Builder>::new_current_thread`, or
//! `tokio::runtime::LocalRuntime::new`.

use crate::rules::{Exception, Finding};
use crate::scan::Facts;

/// Whether a written path names a constructor of `tokio::runtime::Builder`.
pub(crate) fn reserves(path: &str) -> bool {
    let last = path.rsplit("::").next();
    last.is_some_and(|last| ["new_current_thread", "new_multi_thread"].contains(&last))
}

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for builder in &facts.runtime_builders {
        let area = if builder.test { "test" } else { "prod" };
        let scope = if builder.scope.is_empty() {
            "file"
        } else {
            &builder.scope
        };
        out.push(Finding {
            rule: "R11.runtime",
            path: builder.path.clone(),
            line: builder.line,
            test: false,
            subject: builder.path.clone(),
            key: format!("{area} {scope}"),
            message: format!("`{}` builds a Tokio runtime", builder.name),
            hint: "use #[tokio::test] in a test, and crates/verona-cli/src/runtime.rs in the \
                   binary; a site that can use neither goes in rules/r11.rs with its reason"
                .to_owned(),
            allowed: None,
        });
    }
}

/// The sites that may build a runtime. The ordinary exception checks reject
/// a second builder under a listed key, and an entry whose builder is gone.
pub(crate) fn reviewed() -> impl Iterator<Item = Exception> {
    REVIEWED.iter().flat_map(|&(reason, sites)| {
        sites.iter().map(move |&(file, key)| Exception {
            identity: ("R11.runtime", file, key),
            count: 1,
            reason,
        })
    })
}

/// A reason, and the file and key of each site that it covers.
type Reviewed = (&'static str, &'static [(&'static str, &'static str)]);

const REVIEWED: &[Reviewed] = &[
    (
        "this module builds the one runtime of a verona process (#792)",
        &[
            ("crates/verona-cli/src/runtime.rs", "prod fn run"),
            ("crates/verona-cli/src/runtime.rs", "prod fn serve"),
            ("crates/verona-cli/src/runtime.rs", "prod fn one_shot"),
            ("crates/verona-cli/src/runtime.rs", "prod fn offline"),
        ],
    ),
    (
        "the script Runtime trait is synchronous and its callers can be inside a runtime, so \
         the worker's I/O runs on a runtime of its own (#792)",
        &[(
            "crates/verona-script/src/monty/worker.rs",
            "prod fn isolated",
        )],
    ),
    (
        "a debug build drops an idle runtime to learn whether this thread may block, and runs \
         nothing on it",
        &[(
            "crates/verona-core/src/api.rs",
            "prod fn assert_blocking_allowed",
        )],
    ),
    (
        "proptest! takes synchronous test functions, so #[tokio::test] cannot apply",
        &[
            (
                "crates/verona-core/src/checkpoints/tests/hidden.rs",
                "test fn a_checkpoint_and_the_file_tools_agree_on_every_path",
            ),
            ("crates/verona-core/src/compaction/focus.rs", "test file"),
            ("crates/verona-core/src/decisions/tests.rs", "test file"),
            (
                "crates/verona-core/src/decisions/tests/authority.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/interrupt/retirement.rs",
                "test file",
            ),
            ("crates/verona-core/src/loop.rs", "test mod tests"),
            (
                "crates/verona-core/src/scheduler/tests/scripts.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/scheduler/tests/shadow_capture.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/scheduler/tests/shadow_capture/goals.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/scope_tools/tests/costs.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/scope_tools/tests/request_cut.rs",
                "test file",
            ),
            (
                "crates/verona-core/src/scope_tools/tests/succeed.rs",
                "test file",
            ),
            ("crates/verona-lsp/src/transport.rs", "test mod tests"),
            ("crates/verona-protocol/tests/wire.rs", "test file"),
            ("crates/verona-provider/src/ws/tests.rs", "test file"),
            ("crates/verona-tools-patch/tests/scenarios.rs", "test file"),
            ("crates/verona-tools/tests/sources.rs", "test file"),
        ],
    ),
    (
        "a proptest! case calls this function, so it has to be synchronous",
        &[(
            "crates/verona-core/tests/engine_api/anthropic_faults.rs",
            "test fn run",
        )],
    ),
    (
        "the tests also replay a session, which may not run on a runtime's thread",
        &[(
            "crates/verona-core/tests/session_reader.rs",
            "test fn block_on",
        )],
    ),
    (
        "decision-eval takes the function that drives a run, and the test runs live jobs twice \
         in a process where crate::runtime builds one runtime",
        &[(
            "crates/verona-cli/src/decision_eval.rs",
            "test mod tests::fn block_on",
        )],
    ),
    (
        "the test needs a limit of one blocking thread, which #[tokio::test] cannot set",
        &[
            (
                "crates/verona-catalog/src/refresh.rs",
                "test mod tests::fn a_download_is_published_on_the_blocking_pool",
            ),
            (
                "crates/verona-tools-fs/src/write.rs",
                "test mod testing::fn with_one_blocking_thread",
            ),
        ],
    ),
    (
        "the test enters a runtime that has already stopped",
        &[
            (
                "crates/verona-catalog/src/refresh.rs",
                "test mod tests::fn a_refresh_on_a_stopped_runtime_fails_without_touching_the_cache",
            ),
            (
                "crates/verona-tools-fs/src/write.rs",
                "test mod tests::fn a_diff_that_a_stopped_runtime_drops_says_the_file_was_written",
            ),
        ],
    ),
    (
        "a call that blocks on a pipe also blocks the end of its runtime, so the runtime lives \
         on a thread that the test can leave behind",
        &[(
            "crates/verona-tools-fs/src/ignore.rs",
            "test mod irregular_files::fn call_in_time",
        )],
    ),
];

#[cfg(test)]
mod tests {
    use super::reviewed;
    use crate::rules::{Finding, check, enforced_in};
    use crate::scan::Facts;

    const FILE: &str = "crates/verona-a/src/lib.rs";

    /// The key and line of each finding, all of R11 and in [`FILE`].
    fn keys(findings: &[Finding]) -> Vec<(&str, usize)> {
        findings
            .iter()
            .map(|f| {
                assert_eq!((f.rule, f.subject.as_str()), ("R11.runtime", FILE));
                (f.key.as_str(), f.line)
            })
            .collect()
    }

    #[test]
    fn a_builder_is_reported_under_any_name_in_product_and_test_code() {
        let code = "\
use tokio::runtime::{self, Builder, Builder as B};
type Alias = Builder;
fn full() { tokio::runtime::Builder::new_current_thread().build(); }
fn module() { runtime::Builder::new_multi_thread().build(); }
fn renamed() { B::new_current_thread().build(); }
fn alias() { build(&mut Alias::new_multi_thread()); }
fn passed() { build_with(Builder::new_current_thread); }
#[cfg(test)]
mod tests {
    #[test]
    fn drives() { super::Builder::new_current_thread().build(); }
}
";
        assert_eq!(
            keys(&enforced_in(&[("verona-a", FILE, code)])),
            [
                ("prod fn full", 3),
                ("prod fn module", 4),
                ("prod fn renamed", 5),
                ("prod fn alias", 6),
                ("prod fn passed", 7),
                ("test mod tests::fn drives", 11),
            ]
        );
    }

    #[test]
    fn a_builder_inside_a_macro_is_reported() {
        let code = "\
proptest! {
    #[test]
    fn holds(n in 0..4) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async { n });
    }
}
fn expression() { assert!(Builder::new_multi_thread().build().is_ok()); }
";
        assert_eq!(
            keys(&enforced_in(&[("verona-a", FILE, code)])),
            [("prod file", 4), ("prod fn expression", 8)]
        );
    }

    #[test]
    fn the_tokio_macros_and_other_names_are_not_reported() {
        let code = "\
#[tokio::main]
async fn main() {}
#[tokio::test]
async fn one() {}
#[tokio::test(flavor = \"multi_thread\")]
async fn many() {}
// tokio::runtime::Builder::new_current_thread()
fn other() { MontyRuntime::new(\"Builder::new_multi_thread\"); thread::Builder::new(); }
";
        assert_eq!(keys(&enforced_in(&[("verona-a", FILE, code)])), []);
    }

    #[test]
    fn a_reviewed_site_covers_one_builder_and_goes_stale_with_it() {
        let entry = reviewed()
            .find(|e| e.identity.2 == "prod fn serve")
            .expect("the runtime module is reviewed");
        for (builders, problem) in [
            (0, Some("Remove the stale entry")),
            (1, None),
            (2, Some("Fix the extra findings")),
        ] {
            let body = "Builder::new_multi_thread().build();".repeat(builders);
            let code = format!("fn serve() {{ {body} }}");
            let facts = Facts::from_sources(&[("verona-cli", entry.identity.1, &code)]);
            let results = check(&facts, None, &[entry]);
            let enforced = results.findings.iter().filter(|f| f.enforced()).count();
            assert_eq!(enforced, builders.saturating_sub(1), "{results:?}");
            match (problem, results.exception_errors.as_slice()) {
                (None, []) => {}
                (Some(problem), [error]) => assert!(error.contains(problem), "{error}"),
                (_, errors) => panic!("{errors:?}"),
            }
        }
    }
}
