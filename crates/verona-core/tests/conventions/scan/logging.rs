//! Written logging and export paths, before macro expansion (#1066).
//!
//! Run `cargo test -p verona-core --test conventions -- --ignored --exact scan::logging::inventory --nocapture`.
//! This is a review list. A method name alone says nothing about its receiver.
//! See [the initial inventory](../logging.md) for the other inputs to review.

use std::collections::BTreeSet;

use proc_macro2::{Ident, Span, TokenStream, TokenTree};
use syn::{Attribute, ItemExternCrate, ItemUse, Meta, Path, Visibility, spanned::Spanned as _};

use super::{FileScan, line};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Site {
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) scope: String,
    pub(crate) test: bool,
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    pub(crate) alias: Option<String>,
}

fn spelling(path: &Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn backend(name: &str) -> bool {
    matches!(
        name,
        "tracing"
            | "tracing_core"
            | "tracing_attributes"
            | "tracing_subscriber"
            | "tracing_log"
            | "log"
            | "opentelemetry"
            | "opentelemetry_sdk"
            | "opentelemetry_otlp"
            | "tracing_opentelemetry"
            | "verona_log"
            | "verona_log_macros"
    )
}

fn diagnostic_macro(name: &str) -> bool {
    matches!(
        name,
        "trace"
            | "debug"
            | "info"
            | "warn"
            | "error"
            | "event"
            | "log"
            | "span"
            | "trace_span"
            | "debug_span"
            | "info_span"
            | "warn_span"
            | "error_span"
            | "dbg"
            | "eprintln"
            | "eprint"
            | "println"
            | "print"
    )
}

fn candidate_method(name: &str) -> bool {
    matches!(
        name,
        "record"
            | "record_all"
            | "record_error"
            | "log"
            | "event"
            | "emit"
            | "new_span"
            | "instrument"
            | "with_subscriber"
            | "with_current_subscriber"
            | "span_builder"
            | "start_with_context"
            | "set_attribute"
            | "set_attributes"
            | "with_attributes"
            | "set_status"
            | "update_name"
            | "add_event"
            | "try_init"
    )
}

impl FileScan<'_> {
    fn logging_site(
        &mut self,
        span: Span,
        kind: &'static str,
        name: String,
        alias: Option<String>,
    ) {
        self.facts.logging.push(Site {
            path: self.src.path.to_owned(),
            line: line(span),
            scope: self.scope(),
            test: self.in_test(),
            kind,
            name,
            alias,
        });
    }

    pub(super) fn logging_use(&mut self, item: &ItemUse) {
        let kind = if matches!(item.vis, Visibility::Inherited) {
            "use"
        } else {
            "re-export"
        };
        super::imports("", &item.tree, &mut |path, alias, span| {
            self.logging_site(span, kind, path, alias);
        });
    }

    pub(super) fn logging_extern(&mut self, item: &ItemExternCrate) {
        self.logging_site(
            item.ident.span(),
            "extern",
            item.ident.to_string(),
            item.rename.as_ref().map(|(_, i)| i.to_string()),
        );
    }

    pub(super) fn logging_path(&mut self, path: &Path) {
        if path.segments.len() >= 2 {
            self.logging_site(path.span(), "path", spelling(path), None);
        }
    }

    pub(super) fn logging_method(&mut self, method: &Ident) {
        let name = method.to_string();
        if candidate_method(&name) {
            self.logging_site(method.span(), "method", name, None);
        }
    }

    pub(super) fn logging_attribute(&mut self, attr: &Attribute) {
        if let Meta::List(meta) = &attr.meta
            && meta.path.is_ident("cfg_attr")
        {
            self.logging_tokens(meta.tokens.clone());
        }
        if !attr.path().is_ident("doc") {
            self.logging_site(attr.span(), "attribute", spelling(attr.path()), None);
        }
    }

    pub(super) fn logging_macro(&mut self, path: &Path) {
        self.logging_site(path.span(), "macro", spelling(path), None);
    }

    /// A macro body that did not parse as expressions can still contain
    /// executable paths, for example on the right of a `macro_rules` arm.
    pub(super) fn logging_tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<_> = tokens.into_iter().collect();
        let mut path = String::new();
        for (i, token) in tokens.iter().enumerate() {
            let tail = &tokens[i + 1..];
            if let TokenTree::Ident(ident) = token {
                path.push_str(&ident.to_string());
                match tail {
                    [TokenTree::Punct(a), TokenTree::Punct(b), ..]
                        if a.as_char() == ':' && b.as_char() == ':' =>
                    {
                        path.push_str("::");
                        continue;
                    }
                    [TokenTree::Punct(p), TokenTree::Group(_), ..] if p.as_char() == '!' => {
                        self.logging_site(ident.span(), "macro", path.clone(), None);
                    }
                    _ if i != 0
                        && matches!(&tokens[i - 1], TokenTree::Punct(p) if p.as_char() == '.') =>
                    {
                        self.logging_method(ident);
                    }
                    _ if ident == "instrument" => {
                        self.logging_site(ident.span(), "attribute", path.clone(), None);
                    }
                    _ if path.contains("::") || backend(&path) => {
                        self.logging_site(ident.span(), "path", path.clone(), None);
                    }
                    _ => {}
                }
            } else if matches!(token, TokenTree::Punct(p) if p.as_char() == ':') {
                continue;
            } else if let TokenTree::Group(g) = token {
                self.logging_tokens(g.stream());
            }
            path.clear();
        }
    }
}

/// Resolve local names conservatively across a file, including aliases
/// declared after the first call. Paths from another module or a glob
/// still require review at the import site.
pub(super) fn retain_candidates(sites: &mut Vec<Site>) {
    let mut names = BTreeSet::new();
    loop {
        let before = names.len();
        for site in &*sites {
            if let Some(alias) = &site.alias
                && site
                    .name
                    .split("::")
                    .any(|s| backend(s) || names.contains(s))
            {
                names.insert(alias.clone());
            }
        }
        if names.len() == before {
            break;
        }
    }
    sites.retain(|site| {
        let mut parts = site.name.rsplit("::");
        let last = parts.next().unwrap_or_default();
        match site.kind {
            "method" => true,
            "attribute" if last == "instrument" => true,
            "macro" if diagnostic_macro(last) => true,
            "path"
                if parts.next().is_some_and(|name| match name {
                    "Record" | "Span" | "KeyValue" | "SpanExporter" | "__private" => true,
                    "Event" => matches!(last, "new" | "new_child_of" | "dispatch" | "child_of"),
                    _ => false,
                }) =>
            {
                true
            }
            _ => site
                .name
                .split("::")
                .any(|s| backend(s) || names.contains(s)),
        }
    });
}

#[test]
#[ignore = "prints logging candidates for review"]
fn inventory() {
    let workspace = crate::workspace();
    assert!(
        workspace.problems.is_empty(),
        "fix R0 findings before taking an inventory"
    );
    let mut sites: Vec<_> = workspace.facts.logging.iter().collect();
    sites.sort_unstable();
    for site in sites {
        let area = if site.test { "test" } else { "production" };
        let alias = site
            .alias
            .as_ref()
            .map_or_else(String::new, |a| format!(" as {a}"));
        println!(
            "{area}\t{}:{}\t{}\t{}\t{}{alias}",
            site.path, site.line, site.scope, site.kind, site.name
        );
    }
}

#[test]
fn follows_imports_even_inside_a_wrapper_but_skips_prose() {
    let facts = super::Facts::from_sources(&[(
        "demo",
        "crates/demo/src/lib.rs",
        r#"
            #[cfg(windows)]
            pub use backend::{warn as notice, span::*, instrument as observe};
            #[observe]
            fn attempt() { notice!("message"); }
            macro_rules! wrap {
                ($value:expr) => { checked!(slot = { notice!("inside"); $value }) };
            }
            extern crate tracing as backend;
            #[cfg(test)]
            fn sample() {
                let _ = "tracing::info!(1)";
                // log::warn!("comment");
                backend::dispatcher::get_default(drop);
                consume!(backend::info!("nested"));
                span.record("n", 42);
            }
        "#,
    )]);
    let sites = &facts.logging;
    let find = |kind, name| {
        sites
            .iter()
            .filter(move |s| s.kind == kind && s.name == name)
    };
    assert_eq!(find("extern", "tracing").count(), 1);
    assert_eq!(find("re-export", "backend::span::*").count(), 1);
    assert_eq!(find("attribute", "observe").count(), 1);
    let calls: Vec<_> = find("macro", "notice").map(|s| s.scope.as_str()).collect();
    assert_eq!(calls, ["fn attempt", "macro wrap"]);
    assert!(find("macro", "backend::info").next().unwrap().test);
    assert_eq!(find("path", "backend::dispatcher::get_default").count(), 1);
    assert!(find("method", "record").next().unwrap().test);
    assert_eq!(find("macro", "tracing::info").count(), 0);
    assert_eq!(find("macro", "log::warn").count(), 0);
}
