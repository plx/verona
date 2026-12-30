//! Source-level logging guard and ratchet fixtures (#1067, #1075).

use crate::baseline;
use crate::rules::{Finding, assert_none, enforced_in, run};
use crate::scan::{Facts, logging::Route};

const FILE: &str = "crates/verona-client/src/lib.rs";

fn violations(code: &str) -> Vec<Finding> {
    enforced_in(&[("verona-client", FILE, code)])
}

// Check each occurrence. Catching an import alone must not hide a missed call.
fn reject_at(code: &str, lines: &[usize]) {
    let found = violations(code);
    let actual: Vec<_> = found.iter().map(|f| f.line).collect();
    assert_eq!(actual, lines, "{code}\n{found:#?}");
    for f in found {
        assert_eq!(f.rule, "R9.backend", "{f}");
        assert_eq!(f.path, FILE);
        assert!(!f.hint.trim().is_empty(), "{f}");
    }
}

#[test]
fn raw_calls_are_guarded_in_inactive_branches_and_tests_too() {
    for call in [
        r#"::tracing::event!(INFO, "update")"#,
        r#"tracing::span!(INFO, "update")"#,
        r#"r#tracing::r#warn!("update")"#,
        r#"::log::log!(level, "update")"#,
        r#"log::info!("update")"#,
        "log::Record::builder()",
        "opentelemetry_otlp::SpanExporter::builder()",
        "tracing::Span::record(&work, key, n)",
    ] {
        for attrs in ["", "#[cfg(windows)]", "#[cfg(test)]", "#[test]"] {
            reject_at(&format!("{attrs} fn run() {{ {call}; }}"), &[1]);
        }
    }
}

#[test]
fn aliases_reexports_and_globs_are_independent_of_their_callers() {
    reject_at(
        r#"pub use backend::event as report;
        fn run() { report!(INFO, "update"); }
        extern crate tracing as backend;"#,
        &[1, 2, 3],
    );
    reject_at(
        r#"use log::{Record as Entry, warn as note};
        fn run() {
            let _ = Entry::builder();
            note!("update");
        }"#,
        &[1, 1, 3, 4],
    );
    reject_at(
        r#"use tracing::*;
        fn run() { event!(INFO, "update"); }"#,
        &[1, 2],
    );
    reject_at(
        r#"#[macro_use] extern crate tracing;
        fn run() { event!(INFO, "update"); }"#,
        &[1, 2],
    );
}

#[test]
fn checked_and_native_imports_are_scoped_to_their_modules() {
    reject_at(
        r#"mod checked { use verona_log as tracing; }
        fn run() { ::tracing::event!(INFO, "raw"); }
        mod other { fn run() { tracing::event!(INFO, "raw"); } }"#,
        &[2, 3],
    );
    reject_at(
        r#"mod native {
            use tracing::event as report;
            fn run() { report!(INFO, "raw"); }
        }
        mod checked {
            use verona_log::event as report;
            fn run() { report!(INFO, "checked"); }
        }"#,
        &[2, 3],
    );
}

#[test]
fn instrument_is_guarded_even_inside_cfg_attr() {
    reject_at("#[tracing::instrument(skip_all)] fn run() {}", &[1]);
    reject_at(
        "use tracing::instrument as observe;
        #[observe] fn run() {}
        #[cfg_attr(windows, observe(skip_all))] fn other() {}",
        &[1, 2, 3],
    );
    reject_at(
        "#[cfg_attr(unix, cfg_attr(test, tracing::instrument))] fn run() {}",
        &[1],
    );
}

#[test]
fn hidden_helpers_and_the_plain_text_route_require_exact_approval() {
    for call in [
        "verona_log::__private::field::<_, Policy>(&ctx, &n)",
        "verona_log::__private::install_for_cli(opt, setup, warn)",
        r#"verona_log::__private::tracing::event!(INFO, "update")"#,
        r#"verona_log_macros::event!(verona_log, INFO, "update")"#,
        r#"verona_log::log!(INFO, "update")"#,
    ] {
        reject_at(&format!("fn run() {{ {call}; }}"), &[1]);
    }
    reject_at("use verona_log::*;", &[1]);
    reject_at(
        r#"use verona_log as vl;
        use vl::log as send;
        fn run() { send!(WARN, "update"); }"#,
        &[2, 3],
    );
}

#[test]
fn qualified_reexports_do_not_turn_text_records_into_checked_events() {
    for imports in [
        "use verona_log as vl; use self::vl::log as send;",
        "mod bridge { pub use verona_log as vl; } use bridge::vl::log as send;",
    ] {
        let code = format!(
            r#"{imports}
            fn run() {{ send!(INFO, "plain"); }}"#
        );
        let found = violations(&code);
        assert!(
            found.iter().any(|f| f.rule == "R9.backend" && f.line == 2),
            "{code}\n{found:#?}"
        );
        assert_none(&violations(&code.replace("::log as", "::event as")));
    }
    assert_none(&violations(
        "use usage::log as output; fn run() { output::line(); }",
    ));
}

#[test]
fn checked_wrappers_still_inspect_caller_expressions_and_macro_bodies() {
    reject_at(
        r#"use verona_log as vl;
        fn run() {
            vl::warn!("count {n}", n = { tracing::event!(INFO, "raw"); 1 });
            vl::span!(INFO, "wait"; n = sensitive!({ log::log!(level, "raw"); 2 }));
        }
        macro_rules! emit {
            ($v:expr) => { vl::info!("tick"; n = { tracing::warn!("raw"); $v }) };
        }"#,
        &[3, 4, 7],
    );
    for import in ["tracing::event as fire", "tracing::{event as fire}"] {
        let wrapper = "macro_rules! emit {
            ($v:expr) => {{
                use IMPORT;
                fire!(INFO, $v);
            }};
        }";
        reject_at(&wrapper.replace("IMPORT", import), &[3, 4]);
    }
}

#[test]
fn writes_to_raw_handles_are_new_sites() {
    reject_at(
        r#"fn run(span: &tracing::Span) {
            span.record("count", 1);
            let other = tracing::Span::current();
            other.record("count", 2);
        }"#,
        &[1, 2, 3, 4],
    );
    reject_at(
        r#"type Raw = tracing::Span;
        fn run(work: &Raw) {
            work.record("count", 1);
            let copy = work;
            copy.record("count", 2);
        }"#,
        &[1, 3, 5],
    );
    reject_at(
        r#"fn run() { let update = |work: &tracing::Span| {
            work.record("count", 1);
        }; }"#,
        &[1, 2],
    );
}

#[test]
fn checked_calls_user_output_and_unrelated_names_are_permitted() {
    assert_none(&violations(
        r#"use verona_log as vl;
        use vl::{event as report, span, Late};
        macro_rules! emit { ($v:expr) => { vl::info!("tick"; n = $v) }; }
        fn count(field: &Late<u64>, n: u64) { field.record(&n); }
        fn run(journal: &mut Journal, n: u64) {
            let (_, fields) = span!(INFO, "wait"; count: u64);
            count(&fields.count, n);
            report!(INFO, "count {n}", n);
            emit!(n);
            journal.record("count", n);
            let _ = history::Record::new(n);
            // tracing::event!(INFO, "comment")
            println!("tracing::warn! is a code example");
            writeln!(protocol, "{}", frame).unwrap();
        }"#,
    ));
}

#[test]
fn ambiguous_writes_and_erased_argument_types_are_review_only() {
    for call in [
        r#"span.record("count", n)"#,
        r#"verona_log::info!("count {n}", n = format!("{n}"))"#,
        r#"verona_log::warn!("request"; detail = err.to_string())"#,
        r#"verona_log::span!(INFO, "work"; value = key.expose_secret())"#,
    ] {
        let code = format!("fn run() {{ {call}; }}");
        let facts = Facts::from_sources(&[("verona-client", FILE, &code)]);
        let found = run(&facts, None);
        assert!(
            found.iter().any(|f| f.rule == "~R9.review") && !found.iter().any(Finding::enforced),
            "{code}\n{found:#?}"
        );
    }
    let facts = Facts::from_sources(&[(
        "verona-client",
        FILE,
        r#"fn reply() { let answer = format!("{n}"); send(key.expose_secret(), answer); }"#,
    )]);
    assert_none(&run(&facts, None));
}

#[test]
fn site_identity_survives_reformatting_but_never_an_exchange_at_equal_count() {
    for call in [
        r#"tracing::warn!(value = %name, "update")"#,
        r#"opentelemetry::KeyValue::new("key", name)"#,
        r#"tracing::Span::record(&span, "key", name)"#,
    ] {
        let original = format!("fn run() {{ {call}; }}");
        let known = baseline::current(&violations(&original), &["R9"]);
        assert_eq!(known.len(), 1);
        let moved = original.replacen("::", "\n    :: ", 1);
        baseline::compare("R9", &violations(&moved), &known).unwrap();

        let found = violations(&original.replace("name", "body"));
        assert_eq!(found.len(), 1);
        let error = baseline::compare("R9", &found, &known).expect_err(call);
        assert!(error.contains("new R9 findings"), "{error}");
        assert!(error.contains("(now 0)"), "{error}");
    }
}

#[test]
fn adding_a_lint_expectation_does_not_exchange_an_existing_write_or_its_dispatcher() {
    let original = r#"fn finish(s: &tracing::Span) {
        tracing::dispatcher::with_default(&d, || {
            s.record("n", n);
        });
    }"#;
    let annotated = original.replace(
        "s.record",
        r#"#[expect(clippy::disallowed_methods, reason = "legacy setter")]
            s.record"#,
    );
    let known = baseline::current(&violations(original), &["R9"]);
    assert_eq!(known.len(), 3);
    baseline::compare("R9", &violations(&annotated), &known).unwrap();
    let changed = annotated.replace(r#"s.record("n", n)"#, r#"s.record("n", m)"#);
    assert!(baseline::compare("R9", &violations(&changed), &known).is_err());
}

// An exception moved up to a whole impl still satisfies Clippy, and the
// normalized call is unchanged. Check its scope separately from the key.
fn unscoped_writes(facts: &Facts) -> Vec<String> {
    facts
        .logging
        .iter()
        .filter(|site| site.route == Route::Native && site.record_without_expectation)
        .map(|site| {
            format!(
                "{}:{}: put the reasoned clippy::disallowed_methods expectation \
                 directly on the approved native record call",
                site.path, site.line
            )
        })
        .collect()
}

#[test]
fn native_record_exceptions_cover_only_the_write() {
    let problems = unscoped_writes(&crate::workspace().facts);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn an_enclosing_expectation_cannot_authorize_a_native_update() {
    let scan = |code: &str| unscoped_writes(&Facts::from_sources(&[("verona-client", FILE, code)]));
    let attr = r#"#[expect(clippy::disallowed_methods, reason = "native fixture")]"#;
    // The facade holds its native span in a private field. Its receiver
    // is identified by the owner file, without an explicit parameter type.
    let facade = |outer: &str, inner: &str| {
        let code = format!(
            "{outer} impl Late {{ fn record(&self) {{ {inner} self.owner.raw.record(k, v); }} }}"
        );
        unscoped_writes(&Facts::from_sources(&[(
            "verona-log",
            "crates/verona-log/src/span.rs",
            &code,
        )]))
    };
    assert_eq!(facade("", attr), Vec::<String>::new());
    assert_eq!(facade(attr, "").len(), 1);

    let write = r#"span.record("count", n);"#;
    let signature = "fn probe(span: &tracing::Span)";
    let local = format!("{signature} {{ {attr} {write} }}");
    let reader =
        "fn read(event: &tracing::Event, book: &Book) { event.record(v); book.record(k, v); }";
    for allowed in [local.as_str(), reader] {
        assert_eq!(scan(allowed), Vec::<String>::new(), "{allowed}");
    }
    for code in [
        format!("{attr}\n{signature} {{ {write} }}"),
        format!("{signature} {{\n{write} }}"),
        format!(
            "{signature} {{\n{} {write} }}",
            attr.replace("native fixture", " ")
        ),
        format!("{signature} {{\n{attr} {write} {write} }}"),
    ] {
        let problems = scan(&code);
        assert_eq!(problems.len(), 1, "{code}");
        assert!(problems[0].contains("lib.rs:2:"), "{problems:?}");
    }
}

#[test]
fn the_baseline_distinguishes_literal_payloads_without_printing_them() {
    let code = r#"fn send() { tracing::warn!("original fixture"); }"#;
    let known = baseline::current(&violations(code), &["R9"]);
    let replacement = violations(&code.replace("original", "changed"));
    let error = baseline::compare("R9", &replacement, &known).expect_err("different literal");
    assert!(error.contains("verona_log"), "{error}");
    assert!(error.contains("(now 0)"), "{error}");
    assert!(!error.contains("fixture"), "{error}");
}

#[test]
fn a_backend_owner_cannot_add_a_new_emitter_in_an_authorized_file() {
    for (krate, path) in [
        ("verona-telemetry", "crates/verona-telemetry/src/init.rs"),
        ("verona-log", "crates/verona-log/src/emit.rs"),
    ] {
        let code = r#"fn added() { tracing::event!(INFO, "new"); }"#;
        let found = enforced_in(&[(krate, path, code)]);
        assert_eq!(found.len(), 1, "{path}\n{found:#?}");
        assert_eq!(found[0].rule, "R9.backend");
    }
}

#[test]
fn removing_or_replacing_a_backend_edge_requires_retiring_the_original_key() {
    let mut facts = Facts::default();
    facts.logging_dependencies.push((
        "crates/verona-client/Cargo.toml".into(),
        "tracing normal default".into(),
    ));
    let initial = run(&facts, None);
    let known = baseline::current(&initial, &["R9"]);
    assert_eq!(known.len(), 1);
    baseline::compare("R9", &initial, &known).unwrap();
    facts.logging_dependencies[0]
        .1
        .push_str(" as instrumentation");
    let changed = run(&facts, None);
    let error = baseline::compare("R9", &changed, &known).expect_err("renamed dependency");
    assert!(
        error.contains("as instrumentation") && error.contains("(now 0)"),
        "{error}"
    );
    facts.logging_dependencies.clear();
    let removed = run(&facts, None);
    assert!(baseline::compare("R9", &removed, &known).is_err());
    assert!(baseline::shrink(&baseline::current(&removed, &["R9"]), Some(&known)).is_empty());
}

#[test]
fn an_exception_must_name_a_specific_site_even_if_its_count_matches() {
    use crate::rules::{Exception, check};
    let facts = Facts::from_sources(&[("verona-client", FILE, "use tracing::*;")]);
    let exception = Exception {
        identity: ("R9.backend", FILE, "prod file / use tracing::*"),
        count: 1,
        reason: "fixture observer",
    };
    let result = check(&facts, None, &[exception]);
    assert_eq!(result.findings[0].identity(), exception.identity);
    assert!(result.findings[0].enforced());
    assert!(result.exception_errors[0].contains("specific logging site"));

    let exact = Exception {
        identity: ("R9.backend", FILE, "prod file / use tracing::Dispatch"),
        ..exception
    };
    let source = "use tracing::Dispatch;";
    let once = Facts::from_sources(&[("verona-client", FILE, source)]);
    let permitted = check(&once, None, &[exact]);
    assert_eq!(permitted.exception_errors, Vec::<String>::new());
    assert_eq!(permitted.findings[0].allowed, Some(exact.reason));
    let stale = check(&Facts::default(), None, &[exact]);
    assert_eq!(stale.exception_errors.len(), 1);
}
