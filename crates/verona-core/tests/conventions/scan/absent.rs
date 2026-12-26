//! Where a file, object or Git read has its error thrown away (#791).
//!
//! [`FileScan::absent_method`] and [`FileScan::absent_match`] record each
//! `.ok()` on such a read and each `Err(_)` arm of a `match` on one. The
//! syntax tree has no comments, so [`FileScan::absent_marks`] looks for the
//! marker in the file's text. R14 reports what has none.

use syn::ext::IdentExt as _;
use syn::spanned::Spanned as _;
use syn::{Expr, ExprMatch, ExprMethodCall, Pat};

use super::{FileScan, line};

/// The comment that says why an error counts as absence. A reason follows it.
pub(crate) const MARKER: &str = "// absent-ok:";

/// A discarded error of a read.
#[derive(Debug, Clone)]
pub(crate) struct Discard {
    pub(crate) path: String,
    pub(crate) line: usize,
    /// The items around it, as for a [`super::Def`].
    pub(crate) scope: String,
    pub(crate) test: bool,
    /// The read as written, without its arguments, such as `fs::metadata`.
    pub(crate) read: String,
    /// `.ok()` or `Err(_)`.
    pub(crate) how: &'static str,
    /// Whether the marker is at the site, with a reason.
    pub(crate) marked: bool,
}

/// Methods of `Path`, `DirEntry` and `verona_exec::env::Environment` that read
/// the file system. No other type in the workspace has a method with one of
/// these names whose error may be dropped without a word.
const METHODS: &[&str] = &[
    "canonicalize",
    "metadata",
    "physical_path",
    "read_dir",
    "read_dir_prefix",
    "read_link",
    "read_prefix",
    "symlink_metadata",
    "try_exists",
];

/// The functions of `verona-core` and `verona-store` that read an object.
const OBJECT_READS: &[&str] = &["read_existing", "read_object", "read_stored_object"];

/// Methods that pass an error on, so that a discard after one of them still
/// drops the error of the read.
const PASS_ON: &[&str] = &["and_then", "as_ref", "inspect_err", "map", "map_err"];

/// Names the read whose `Result` an expression is, if it is one.
fn read(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Await(e) => read(&e.base),
        Expr::Group(e) => read(&e.expr),
        Expr::Paren(e) => read(&e.expr),
        Expr::Reference(e) => read(&e.expr),
        Expr::Call(call) => {
            let Expr::Path(function) = &*call.func else {
                return None;
            };
            let names: Vec<String> = function
                .path
                .segments
                .iter()
                .map(|s| s.ident.unraw().to_string())
                .collect();
            let (last, before) = names.split_last()?;
            let owner = before.last().map(String::as_str);
            let reads = matches!(
                (owner, last.as_str()),
                (Some("fs"), _) | (Some("File"), "open") | (Some("git"), "inspect")
            ) || OBJECT_READS.contains(&last.as_str());
            reads.then(|| names.join("::"))
        }
        Expr::MethodCall(call) => {
            let name = call.method.unraw().to_string();
            if PASS_ON.contains(&name.as_str()) {
                return read(&call.receiver);
            }
            let reads = METHODS.contains(&name.as_str())
                || OBJECT_READS.contains(&name.as_str())
                || (["get", "meta", "exists"].contains(&name.as_str())
                    && is_object_store(&call.receiver));
            reads.then_some(name)
        }
        _ => None,
    }
}

/// Whether an expression is an object store by its name: a variable, field
/// or method such as `store`, `self.env.store`, `objects` or `session.store()`.
fn is_object_store(expr: &Expr) -> bool {
    let name = match expr {
        Expr::Path(path) => path.path.segments.last().map(|s| &s.ident),
        Expr::Field(field) => match &field.member {
            syn::Member::Named(name) => Some(name),
            syn::Member::Unnamed(_) => None,
        },
        Expr::MethodCall(call) => Some(&call.method),
        Expr::Paren(e) => return is_object_store(&e.expr),
        Expr::Reference(e) => return is_object_store(&e.expr),
        _ => None,
    };
    name.is_some_and(|name| {
        let name = name.unraw().to_string();
        name == "objects" || name == "store" || name.ends_with("_store")
    })
}

/// The `Err(_)` or `Err(..)` in a pattern, also as one case of several.
fn dropped_error(pat: &Pat) -> Option<&Pat> {
    match pat {
        Pat::Or(cases) => cases.cases.iter().find_map(dropped_error),
        Pat::Guard(guarded) => dropped_error(&guarded.pat),
        Pat::Paren(inner) => dropped_error(&inner.pat),
        Pat::TupleStruct(tuple) => {
            let is_err = tuple.path.segments.last().is_some_and(|s| s.ident == "Err");
            let ignored = matches!(tuple.elems.first(), Some(Pat::Wild(_) | Pat::Rest(_)));
            (is_err && ignored).then_some(pat)
        }
        _ => None,
    }
}

/// Whether the line, or the comment directly above it, has the marker and a
/// reason. Lines count from 1.
fn marked(lines: &[&str], number: usize) -> bool {
    let has_reason = |line: &str| {
        line.split_once(MARKER)
            .is_some_and(|(_, reason)| !reason.trim().is_empty())
    };
    let above = lines[..number - 1]
        .iter()
        .rev()
        .map(|line| line.trim_start())
        .take_while(|line| line.starts_with("//"));
    has_reason(lines[number - 1])
        || above
            .into_iter()
            .any(|line| line.starts_with(MARKER) && has_reason(line))
}

impl FileScan<'_> {
    fn discard(&mut self, at: proc_macro2::Span, read: String, how: &'static str) {
        self.facts.discards.push(Discard {
            path: self.src.path.to_owned(),
            line: line(at),
            scope: self.scope(),
            test: self.in_test(),
            read,
            how,
            marked: false,
        });
    }

    pub(super) fn absent_method(&mut self, call: &ExprMethodCall) {
        if call.method == "ok"
            && call.args.is_empty()
            && let Some(read) = read(&call.receiver)
        {
            self.discard(call.method.span(), read, ".ok()");
        }
    }

    pub(super) fn absent_match(&mut self, matched: &ExprMatch) {
        let Some(read) = read(&matched.expr) else {
            return;
        };
        for arm in &matched.arms {
            if let Some(pat) = dropped_error(&arm.pat) {
                self.discard(pat.span(), read.clone(), "Err(_)");
            }
        }
    }

    /// Notes which discards of the file `text` have the marker.
    pub(super) fn absent_marks(&mut self, text: &str) {
        let lines: Vec<&str> = text.lines().collect();
        for discard in &mut self.facts.discards {
            discard.marked = marked(&lines, discard.line);
        }
    }
}
