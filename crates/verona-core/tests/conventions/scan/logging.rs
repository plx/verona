//! Logging and export sites before expansion (#1066, #1067, #1075).
//!
//! Run `bazel test //crates/verona-core:conventions_test --test_arg=--ignored --test_arg=--exact
//! --test_arg=scan::logging::inventory --test_arg=--nocapture --test_output=all`.
//! See [the initial inventory](../logging.md) and [the enforcement rule](crate::rules::r9).

mod resolve;

use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use quote::ToTokens as _;
use syn::{
    Attribute, Expr, ExprMethodCall, ItemExternCrate, ItemUse, Local, Macro, Meta, Pat, PatType,
    Path, Token, Type, Visibility, ext::IdentExt as _, punctuated::Punctuated,
    spanned::Spanned as _,
};

use super::{FileScan, line};
pub(crate) use resolve::Route;
pub(super) use resolve::retain_candidates;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Site {
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) scope: String,
    pub(crate) test: bool,
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    pub(crate) alias: Option<String>,
    pub(crate) route: Route,
    /// Retain token spelling only to distinguish sites. Never echo arguments in diagnostics.
    pub(crate) input: String,
    pub(crate) erased: bool,
    pub(crate) receiver: String,
    pub(crate) record_without_expectation: bool,
}

fn spelling(path: &Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.unraw().to_string())
        .collect::<Vec<_>>()
        .join("::")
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
            | "build_with_context"
            | "build_with_config"
            | "start_span"
    )
}

/// Inspect expressions inside a checked call, ignoring names inside literals.
fn loses_type(tokens: TokenStream) -> bool {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(g) if loses_type(g.stream()) => return true,
            TokenTree::Ident(name) => match name.unraw().to_string().as_str() {
                "format" | "format_args" | "stringify" if matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '!') =>
                {
                    return true;
                }
                "to_string" | "expose" | "expose_secret" | "as_secret_str"
                    if matches!(tokens.peek(), Some(TokenTree::Group(_))) =>
                {
                    return true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    false
}

/// Adding a statement-level lint expectation must not change either that
/// call or the dispatcher call enclosing it. Leave cfg, macros and literals
/// intact. This stream is used only to identify call sites.
fn without_expectations(tokens: TokenStream) -> TokenStream {
    let mut input = tokens.into_iter().peekable();
    let mut output = TokenStream::new();
    while let Some(mut token) = input.next() {
        if matches!(&token, TokenTree::Punct(p) if p.as_char() == '#')
            && let Some(TokenTree::Group(attr)) = input.peek()
            && attr.delimiter() == Delimiter::Bracket
            && matches!(attr.stream().into_iter().next(), Some(TokenTree::Ident(name)) if name == "expect")
        {
            input.next();
            continue;
        }
        if let TokenTree::Group(group) = token {
            token = TokenTree::Group(Group::new(
                group.delimiter(),
                without_expectations(group.stream()),
            ));
        }
        output.extend([token]);
    }
    output
}

impl FileScan<'_> {
    fn logging_site(
        &mut self,
        span: Span,
        kind: &'static str,
        name: String,
        alias: Option<String>,
    ) -> &mut Site {
        self.facts.logging.push(Site {
            path: self.src.path.to_owned(),
            line: line(span),
            scope: self.scope(),
            test: self.in_test(),
            kind,
            name,
            alias,
            route: Route::Other,
            input: String::new(),
            receiver: String::new(),
            erased: false,
            record_without_expectation: false,
        });
        self.facts.logging.last_mut().expect("just pushed")
    }

    pub(super) fn logging_use(&mut self, item: &ItemUse) {
        let kind = if matches!(item.vis, Visibility::Inherited) {
            "use"
        } else {
            "re-export"
        };
        super::imports("", &item.tree, &mut |path, alias, span| {
            self.logging_site(
                span,
                kind,
                path.replace("r#", ""),
                alias.map(|s| s.replace("r#", "")),
            );
        });
    }

    pub(super) fn logging_extern(&mut self, item: &ItemExternCrate) {
        self.logging_site(
            item.ident.span(),
            if item
                .attrs
                .iter()
                .any(|attr| attr.path().is_ident("macro_use"))
            {
                "macro_use"
            } else {
                "extern"
            },
            item.ident.unraw().to_string(),
            item.rename.as_ref().map(|(_, i)| i.unraw().to_string()),
        );
    }

    pub(super) fn logging_path(&mut self, path: &Path) {
        if path.segments.len() >= 2 {
            self.logging_site(path.span(), "path", spelling(path), None);
        }
    }

    /// Include the arguments. Two calls to `KeyValue::new` can
    /// otherwise exchange an approved attribute for a different one.
    pub(super) fn logging_call(&mut self, call: &syn::ExprCall, before: usize) {
        let Expr::Path(f) = call.func.as_ref() else {
            return;
        };
        let path = &f.path;
        let site = if path.segments.len() == 1 {
            self.logging_site(path.span(), "call", spelling(path), None)
        } else {
            let Some(first) = self.facts.logging[before..]
                .iter_mut()
                .find(|s| s.kind == "path")
            else {
                return;
            };
            first
        };
        site.input = without_expectations(call.args.to_token_stream()).to_string();
    }

    pub(super) fn logging_alias(&mut self, item: &syn::ItemType) {
        if let Type::Path(ty) = item.ty.as_ref() {
            self.logging_site(
                ty.span(),
                "type",
                spelling(&ty.path),
                Some(item.ident.unraw().to_string()),
            );
        }
    }

    pub(super) fn logging_method(&mut self, method: &ExprMethodCall) {
        let name = method.method.unraw().to_string();
        if candidate_method(&name) {
            let site = self.logging_site(method.method.span(), "method", name, None);
            site.receiver = method.receiver.to_token_stream().to_string();
            site.input = without_expectations(method.to_token_stream()).to_string();
            // Observer reads and checked setters take one argument. Check
            // the receiver after resolution, independently of the site key.
            site.record_without_expectation = site.name == "record"
                && method.args.len() == 2
                && !method.attrs.iter().any(|attr| {
                    super::ledger::expectation_for(attr, |path| {
                        spelling(path) == "clippy::disallowed_methods"
                    })
                    .is_some_and(|reason| !reason.trim().is_empty())
                });
        }
    }

    /// Keep receiver evidence in the same item as the write. A value
    /// called `span`, without a known type or constructor, proves nothing.
    pub(super) fn logging_parameter(&mut self, param: &PatType) {
        let Pat::Ident(ident) = param.pat.as_ref() else {
            return;
        };
        let mut ty = param.ty.as_ref();
        while let Type::Reference(reference) = ty {
            ty = &reference.elem;
        }
        if let Type::Path(ty) = ty {
            self.logging_site(
                ty.span(),
                "binding",
                spelling(&ty.path),
                Some(ident.ident.unraw().to_string()),
            );
        }
    }

    pub(super) fn logging_local(&mut self, local: &Local) {
        let (Pat::Ident(ident), Some(init)) = (&local.pat, &local.init) else {
            return;
        };
        let mut expr = init.expr.as_ref();
        // Follow plain moves, borrows and copies of a known handle.
        loop {
            match expr {
                Expr::MethodCall(m) if m.method == "clone" || m.method == "span" => {
                    expr = &m.receiver;
                }
                Expr::Reference(r) => expr = &r.expr,
                Expr::Paren(p) => expr = &p.expr,
                _ => break,
            }
        }
        let path = match expr {
            Expr::Path(p) => &p.path,
            Expr::Macro(call) => &call.mac.path,
            Expr::Call(call) => match call.func.as_ref() {
                Expr::Path(f) => &f.path,
                _ => return,
            },
            _ => return,
        };
        self.logging_site(
            path.span(),
            "binding",
            spelling(path),
            Some(ident.ident.unraw().to_string()),
        );
    }

    pub(super) fn logging_attribute(&mut self, attr: &Attribute) {
        self.logging_meta(&attr.meta);
    }

    fn logging_meta(&mut self, meta: &Meta) {
        if let Meta::List(list) = meta
            && list.path.is_ident("cfg_attr")
        {
            if let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            {
                for inner in items.iter().skip(1) {
                    self.logging_meta(inner);
                }
            } else {
                self.logging_tokens(list.tokens.clone());
            }
        } else if !meta.path().is_ident("doc") {
            self.logging_site(meta.span(), "attribute", spelling(meta.path()), None)
                .input = meta.to_token_stream().to_string();
            if let Meta::List(list) = meta {
                self.logging_tokens(list.tokens.clone());
            }
        }
    }

    pub(super) fn logging_macro(&mut self, call: &Macro) {
        self.macro_call(call.path.span(), spelling(&call.path), call.tokens.clone());
    }

    fn macro_call(&mut self, span: Span, name: String, args: TokenStream) {
        let site = self.logging_site(span, "macro", name, None);
        site.input = args.to_string();
        site.erased = loses_type(args);
    }

    /// A macro body that did not parse as expressions can still contain
    /// executable paths, for example on the right of a `macro_rules` arm.
    pub(super) fn logging_tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<_> = tokens.into_iter().collect();
        let mut path = String::new();
        let mut skip = 0;
        for (i, token) in tokens.iter().enumerate() {
            if i < skip {
                continue;
            }
            let tail = &tokens[i + 1..];
            if let TokenTree::Ident(ident) = token {
                // Macro bodies may contain imports whose groups are not
                // executable expressions. Give them the same alias handling.
                if ident == "use"
                    && let Some(end) = tail
                        .iter()
                        .position(|t| matches!(t, TokenTree::Punct(p) if p.as_char()==';'))
                    && let Ok(item) =
                        syn::parse2::<ItemUse>(tokens[i..=i + 1 + end].iter().cloned().collect())
                {
                    self.logging_use(&item);
                    path.clear();
                    skip = i + end + 2;
                    continue;
                }
                path.push_str(&ident.unraw().to_string());
                match tail {
                    [TokenTree::Punct(a), TokenTree::Punct(b), ..]
                        if a.as_char() == ':' && b.as_char() == ':' =>
                    {
                        path.push_str("::");
                        continue;
                    }
                    [TokenTree::Punct(p), TokenTree::Group(g), ..] if p.as_char() == '!' => {
                        self.macro_call(ident.span(), path.clone(), g.stream());
                    }
                    [TokenTree::Group(g), ..]
                        if i != 0
                            && matches!(&tokens[i - 1], TokenTree::Punct(p) if p.as_char() == '.') =>
                    {
                        if candidate_method(&path) {
                            let site =
                                self.logging_site(ident.span(), "method", path.clone(), None);
                            if let Some(TokenTree::Ident(name)) =
                                i.checked_sub(2).and_then(|j| tokens.get(j))
                            {
                                site.receiver = name.unraw().to_string();
                            }
                            site.input = format!("{}.{}{}", site.receiver, path, g);
                        }
                    }
                    _ if ident == "instrument" => {
                        self.logging_site(ident.span(), "attribute", path.clone(), None);
                    }
                    _ if path.contains("::") || resolve::known_root(&path) => {
                        let site = self.logging_site(ident.span(), "path", path.clone(), None);
                        if let Some(TokenTree::Group(g)) = tail.first() {
                            site.input = g.stream().to_string();
                        }
                    }
                    _ => {}
                }
            } else if matches!(token, TokenTree::Punct(p) if p.as_char() == ':') {
                continue;
            } else if let TokenTree::Group(g) = token {
                if g.delimiter() == Delimiter::Bracket
                    && i > 0
                    && matches!(&tokens[i-1], TokenTree::Punct(p) if p.as_char()=='#')
                    && let Ok(meta) = syn::parse2::<Meta>(g.stream())
                {
                    self.logging_meta(&meta);
                } else {
                    self.logging_tokens(g.stream());
                }
            }
            path.clear();
        }
    }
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
