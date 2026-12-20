//! In-memory ledger and compatibility fixtures (#1034).

use crate::rules::{Exception, Finding, assert_none, check, enforced};
use crate::scan::Facts;

const OLD: &str = "crates/verona-old/src/items.rs";
const CALLER: &str = "crates/verona-client/src/lib.rs";
const ALIAS: &str = r#"#[deprecated(note = "use new::Name #7")] pub type Name = new::Name;"#;
const USE: &str = r##"#[expect(deprecated, reason = "#7")] fn run(_: verona_old::items::Name) {}"##;

fn sources(items: &str, uses: &str) -> Facts {
    Facts::from_sources(&[("verona-old", OLD, items), ("verona-client", CALLER, uses)])
}

fn findings(items: &str, uses: &str) -> Vec<Finding> {
    enforced(&sources(items, uses))
}

#[test]
fn atomic_moves_leave_no_ledger_and_staged_moves_name_each_use() {
    assert_none(&findings(
        "pub struct New;",
        "fn run(_: verona_old::items::New) {}",
    ));
    assert_none(&findings(ALIAS, USE));
    assert_none(&findings(
        r#"mod legacy {
            #[deprecated(note = "use new::LIMIT #7")] pub const LIMIT: u32 = new::LIMIT;
            #[deprecated(note = "use new::read #8")] pub fn read(n: u32) -> u32 { new::read(n) }
        }"#,
        r##"#[expect(deprecated, reason = "#7")]
        use verona_old::items::legacy::{LIMIT as OLD_LIMIT, Other};
        #[test] fn t() {
            #[expect(deprecated, reason = "#8")]
            let n = verona_old::items::legacy::read(1);
        }"##,
    ));
}

#[test]
fn sharing_an_issue_does_not_keep_siblings_alive() {
    let both = format!(
        r#"{ALIAS}
        #[deprecated(note = "use new::Next #7")] pub type Gone = new::Next;"#
    );
    let got = findings(&both, USE);
    assert_eq!(got.len(), 1, "{got:?}");
    let shown = got[0].to_string();
    for needle in [
        "R5.retire",
        OLD,
        "items::Gone",
        "delete the old path",
        "new::Next",
    ] {
        assert!(shown.contains(needle), "{shown}");
    }
    assert_eq!(findings(ALIAS, "").len(), 1);
    assert_eq!(findings(&both, "").len(), 2);
}

#[test]
fn reject_reexports_nonforwarders_and_missing_issues() {
    for declaration in [
        r#"#[deprecated(note = "use new::A #7")] pub use new::A;"#,
        "#[deprecated] pub type Name = new::Name;",
        r#"#[deprecated(note = "soon")] pub const OLD: u8 = new::LIMIT;"#,
        r##"#[deprecated(note = "#7")] pub fn old() -> u8 { 1 }"##,
        r##"#[deprecated(note = "#7")] pub enum Hidden {}"##,
    ] {
        let got = findings(declaration, "");
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].rule, "R5.migration");
        assert!(got[0].to_string().contains(OLD));
    }
    for src in [
        USE.to_owned(),
        USE.replace("#7", "#8"),
        USE.replace("#7", "later"),
        USE.replace(", reason = \"#7\"", ""),
    ] {
        let got = findings("", &src);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].rule, "R5.migration");
        assert!(got[0].to_string().contains(CALLER));
    }
}

#[test]
fn the_failure_names_the_repair_without_offering_an_invalid_exception() {
    let orphan = findings("", USE);
    let error = crate::baseline::compare("R5", &orphan, &crate::baseline::Counts::new())
        .expect_err("the old path is gone");
    assert!(error.contains(CALLER), "{error}");
    assert!(error.contains("remove the expectation"), "{error}");
    assert!(!error.contains("ALLOWED"), "{error}");
}

#[test]
fn a_short_path_requires_an_explicit_association_and_an_actual_reference() {
    let short = USE.replace("verona_old::items::Name", "Name");
    let ambiguous = findings(ALIAS, &short);
    assert!(ambiguous.iter().any(|f| f.message.contains("ambiguous")));
    let explicit = short.replace("#7", "#7 verona_old::items::Name");
    assert_none(&findings(ALIAS, &explicit));
    for wrong in [
        USE.replace("#7", "#8"),
        explicit.replace("_: Name", "_: other::Name"),
        explicit
            .replace("_: Name", "")
            .replace("{}", r#"{ let _ = "Name"; }"#),
        explicit.replace("#7 verona_old::items::Name", "#7 other::Name"),
    ] {
        let got = findings(ALIAS, &wrong);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.iter().any(|f| f.rule == "R5.retire"));
        assert!(got.iter().any(|f| f.message.contains("orphan")));
    }
}

#[test]
fn a_competing_qualified_path_cannot_fulfil_a_short_name_association() {
    let aliases = format!(
        r#"{ALIAS}
        #[deprecated(note = "use new::Next #7")] pub type Gone = new::Next;"#
    );
    let uses = r##"struct Name;
        #[expect(deprecated, reason = "#7 verona_old::items::Name")]
        fn mixed(_: Name, _: verona_old::items::Gone) {}
        #[expect(deprecated, reason = "#7")]
        fn justified(_: verona_old::items::Gone) {}"##;
    let got = findings(&aliases, uses);
    assert!(
        got.iter().any(|f| f.message.contains("ambiguous")),
        "{got:?}"
    );
    assert!(
        got.iter()
            .any(|f| f.rule == "R5.retire" && f.key.contains("::Name "))
    );
}

#[test]
fn a_named_public_compatibility_exception_retires_with_the_exact_path() {
    let keep = Exception {
        identity: ("R5.retire", OLD, "verona_old::items::Name -> new::Name #7"),
        count: 1,
        reason: "the supported Rust client still imports Name",
    };
    let results = check(&sources(ALIAS, ""), None, &[keep]);
    assert!(results.exception_errors.is_empty(), "{results:?}");
    assert_eq!(results.findings[0].allowed, Some(keep.reason));
    for facts in [
        sources("", ""),
        sources(ALIAS, USE),
        sources(&ALIAS.replace("new::Name", "other::Name"), ""),
    ] {
        let stale = check(&facts, None, &[keep]);
        assert!(stale.exception_errors[0].contains("stale"));
    }
    let blank = Exception {
        reason: " ",
        ..keep
    };
    let errors = check(&sources(ALIAS, ""), None, &[blank]).exception_errors;
    assert!(errors[0].contains("nonblank reason"));
    let broad = Exception { count: 2, ..keep };
    let invalid = Exception {
        identity: ("R5.migration", OLD, "invalid migration entry"),
        ..keep
    };
    for entry in [broad, invalid] {
        let errors = check(&sources(ALIAS, ""), None, &[entry]).exception_errors;
        assert!(errors[0].contains("one named public compatibility path"));
    }
}

#[test]
fn only_the_legacy_adapter_can_expect_the_external_rmcp_deprecation() {
    let legacy = "crates/verona-mcp/src/legacy.rs";
    let code = r#"#![expect(deprecated, reason = "legacy client methods")]
        use rmcp::{ClientHandler, RoleClient};"#;
    let scan = |path: &str, src: &str| enforced(&Facts::from_sources(&[("verona-mcp", path, src)]));
    assert_none(&scan(legacy, code));
    for bad in [
        scan("crates/verona-mcp/src/lib.rs", code),
        scan(legacy, &code.replace("rmcp", "other")),
        scan(legacy, &code.replace("legacy client methods", "#7")),
        scan(legacy, &code.replace("legacy client methods", "")),
        scan(legacy, &code.replace("#!", "#")),
    ] {
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(bad[0].rule, "R5.migration");
    }
}
