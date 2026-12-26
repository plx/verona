//! R14 (#791): a failed read is not absence without a reason.
//!
//! `R14.absent`: in production code, the error of a file, object-store or Git
//! read is not dropped by `.ok()` or by an `Err(_)` arm unless the site says
//! why. Only "not found" is absence. A file that cannot be read, a damaged
//! object or a broken repository is a fault that someone should hear about.
//!
//! The reads are the functions of `std::fs` and `tokio::fs`, `File::open`,
//! the methods `canonicalize`, `metadata`, `symlink_metadata`, `read_link`,
//! `read_dir` and `try_exists`, the methods `read_prefix`, `read_dir_prefix`
//! and `physical_path` of an `Environment`, a `get`, `meta` or `exists` of an
//! object store, `read_object`, `read_stored_object` and `read_existing`, and
//! `git::inspect`. An `.await`, `map`, `map_err`, `and_then`, `as_ref` or
//! `inspect_err` between the read and the discard does not hide it. An
//! `Err(_)` arm with a guard counts too.
//!
//! Where absence is right, write the reason on the line of the `.ok()` or the
//! `Err(_)`, or in the comment directly above that line:
//!
//! ```text
//! // absent-ok: a missing target only leaves the link out of the hint
//! let target = fs::read_link(entry).ok();
//! ```
//!
//! The subject is the file, and the key is the items around the site, such as
//! `fn found`, or `file` at the top of the file.
//!
//! # Limits
//!
//! The rule reads names, not types. It does not see a read through a function
//! that a `use` brings in by its bare name, such as `canonicalize(path)`, or
//! through a helper of the crate, an object store under another name than
//! `store`, `objects` or `.._store`, or the `read` and `exists` of an
//! `Environment`. It does not see other ways to drop an error:
//! `let Ok(..) else`, `if let Ok(..)`, `is_ok_and`, `unwrap_or_default`,
//! `unwrap_or_else(|_| ..)` and a `_` arm. Reviewers check those ([REVIEW.md](../../../../../REVIEW.md)).

use crate::rules::Finding;
use crate::scan::Facts;
use crate::scan::absent::MARKER;

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for discard in facts.discards.iter().filter(|d| !d.test && !d.marked) {
        let scope = if discard.scope.is_empty() {
            "file"
        } else {
            &discard.scope
        };
        out.push(Finding {
            rule: "R14.absent",
            path: discard.path.clone(),
            line: discard.line,
            test: false,
            subject: discard.path.clone(),
            key: scope.to_owned(),
            message: format!("`{}` drops the error of `{}`", discard.how, discard.read),
            hint: format!(
                "return the error, or make only \"not found\" absence. Where any failure is \
                 absence, say why in a comment `{MARKER} <reason>` at the site"
            ),
            allowed: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::rules::enforced_in;

    const FILE: &str = "crates/verona-a/src/lib.rs";

    /// The line and message of each finding, all of R14 and in [`FILE`].
    fn found(code: &str) -> Vec<(usize, String)> {
        enforced_in(&[("verona-a", FILE, code)])
            .into_iter()
            .map(|f| {
                assert_eq!((f.rule, f.subject.as_str()), ("R14.absent", FILE));
                (f.line, f.message)
            })
            .collect()
    }

    /// Whether the rule reports `body`, which must be one finding or none.
    fn reports(body: &str) -> bool {
        let found = found(&format!("async fn f() {{ {body} }}"));
        assert!(found.len() < 2, "{body}: {found:?}");
        !found.is_empty()
    }

    #[test]
    fn a_dropped_error_of_each_read_is_reported() {
        for read in [
            "std::fs::read(path)",
            "fs::read_to_string(path)",
            "tokio::fs::metadata(path).await",
            "File::open(path)",
            "path.canonicalize()",
            "entry.metadata()",
            "path.symlink_metadata()",
            "path.read_link()",
            "path.read_dir()",
            "path.try_exists()",
            "env.read_prefix(&target, cap).await",
            "env.read_dir_prefix(&target, cap).await",
            "env.physical_path(&target).await",
            "store.get(&digest)",
            "self.env.store.meta(&digest)",
            "session.store().get(&digest)",
            "(&self.objects).exists(&digest)",
            "FileObjectStore::read_existing(root, &digest)",
            "controls::read_object::<Config>(session, digest)",
            "git::inspect(root)",
        ] {
            assert!(reports(&format!("{read}.ok();")), "{read}");
            assert!(reports(&format!("let a = {read}.ok()?;")), "{read}");
            let arm = format!("match {read} {{ Ok(v) => v, Err(_) => return }}");
            assert!(reports(&arm), "{read}");
            let kept = format!("match {read} {{ Ok(v) => v, Err(e) => return Err(e) }}");
            assert!(!reports(&kept), "{read}");
            assert!(!reports(&format!("{read}?;")), "{read}");
        }
    }

    #[test]
    fn a_step_between_the_read_and_the_discard_does_not_hide_it() {
        for body in [
            "fs::metadata(path).map(|m| m.len()).ok();",
            "fs::read(path).map_err(LoadError::Io).ok();",
            "fs::read(path).and_then(parse).ok();",
            "tokio::fs::canonicalize(path).await.as_ref().ok();",
            "match (fs::read(path)) { Ok(None) | Err(_) => {} Ok(Some(_)) => {} }",
            "match fs::read(path) { Ok(_) => {} Err(..) => {} }",
            "match fs::read(path) { Ok(_) => {} Err(_) if last => {} Err(e) => fail(e) }",
            "root.and_then(|dir| dir.canonicalize().ok());",
            "assert_eq!(fs::read(path).ok(), None);",
        ] {
            assert!(reports(body), "{body}");
        }
    }

    #[test]
    fn other_results_are_not_reported() {
        for body in [
            "text.parse::<u64>().ok();",
            "headers.get(name).and_then(|v| v.to_str().ok());",
            "fs::metadata(path)?.modified().ok();",
            "client.get(url).ok();",
            "match receiver.recv() { Ok(v) => v, Err(_) => return }",
            "match fs::read(path) { Ok(_) => {} Err(e) if e.kind() == NotFound => {} Err(e) => fail(e) }",
            "// fs::read(path).ok()\n",
        ] {
            assert!(!reports(body), "{body}");
        }
    }

    #[test]
    fn a_marker_with_a_reason_excuses_only_its_own_site() {
        let code = "\
fn same_line() { fs::read(a).ok(); } // absent-ok: a hint
fn above() {
    // absent-ok: a hint that may
    // span lines
    fs::read(a).ok();
}
fn chain() {
    fs::read(a)
        // absent-ok: a hint
        .ok();
}
fn arm() {
    match fs::read(a) {
        Ok(_) => {}
        // absent-ok: a hint
        Err(_) => {}
    }
}
fn no_reason() {
    // absent-ok:
    fs::read(a).ok();
}
fn other_comment() {
    // It is fine.
    fs::read(a).ok();
}
fn too_far() {
    // absent-ok: a hint
    let b = 1;
    fs::read(a).ok();
}
";
        let lines: Vec<usize> = found(code).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines, [21, 25, 30]);
    }

    #[test]
    fn the_key_is_the_item_and_test_code_is_left_out() {
        let code = "\
impl Files {
    fn size(&self) -> Option<u64> { self.path.metadata().ok().map(|m| m.len()) }
}
#[cfg(test)]
mod tests {
    #[test]
    fn reads() { fs::read(path).ok(); }
}
";
        let findings = enforced_in(&[("verona-a", FILE, code)]);
        let [finding] = &findings[..] else {
            panic!("{findings:?}");
        };
        assert_eq!(finding.key, "impl Files::fn size");
        assert_eq!(finding.message, "`.ok()` drops the error of `metadata`");
        assert!(finding.hint.contains("// absent-ok: <reason>"));
    }
}
