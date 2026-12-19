//! Syntactic migration declarations and their explicit uses (#1034).
//!
//! Only the node bearing an expectation contributes paths. Prose, attributes
//! and macro bodies cannot keep a migration alive.

use std::collections::BTreeSet;

use syn::{
    Attribute, Expr, Item, Lit, Meta, Stmt, Token, Type, UseTree, Visibility,
    punctuated::Punctuated,
    spanned::Spanned as _,
    visit::{self, Visit},
};

use super::FileScan;

#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) path: String,
    pub(crate) line: usize,
    column: usize,
    pub(crate) kind: Kind,
}

#[derive(Debug)]
pub(crate) enum Kind {
    Definition {
        old: String,
        replacement: String,
        issue: u64,
    },
    Expectation {
        issue: u64,
        association: Option<String>,
        paths: BTreeSet<String>,
    },
    Invalid(&'static str),
}

fn arguments(attr: &Attribute) -> Punctuated<Meta, Token![,]> {
    attr.parse_args_with(Punctuated::parse_terminated)
        .unwrap_or_default()
}

fn value(args: &Punctuated<Meta, Token![,]>, key: &str) -> Option<String> {
    args.iter().find_map(|meta| {
        if let Meta::NameValue(pair) = meta
            && pair.path.is_ident(key)
            && let Expr::Lit(expr) = &pair.value
            && let Lit::Str(text) = &expr.lit
        {
            return Some(text.value());
        }
        None
    })
}

fn expectation(attr: &Attribute) -> Option<String> {
    if !attr.path().is_ident("expect") {
        return None;
    }
    let args = arguments(attr);
    args.iter()
        .any(|meta| meta.path().is_ident("deprecated"))
        .then(|| value(&args, "reason").unwrap_or_default())
}

// #235 implements deprecated methods from the external rmcp crate. Only that
// file's reasoned inner expectation covers the external API. Rust checks that
// it is still needed. It cannot mark a workspace path as live.
pub(super) fn external_expectation(
    src: super::Source<'_>,
    ast: &syn::File,
) -> Option<proc_macro2::LineColumn> {
    if src.path != "crates/verona-mcp/src/legacy.rs" {
        return None;
    }
    let mut paths = Paths::default();
    for item in &ast.items {
        if let Item::Use(import) = item {
            paths.visit_item_use(import);
        }
    }
    if !paths.names.contains("rmcp::ClientHandler") {
        return None;
    }
    ast.attrs.iter().find_map(|attr| {
        let reason = expectation(attr)?;
        (!reason.trim().is_empty() && !reason.contains('#')).then(|| attr.span().start())
    })
}

fn issue(text: &str) -> Option<u64> {
    let digits = text.strip_prefix('#')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|n| *n > 0)
}

fn replacement(item: &Item) -> Option<&syn::Path> {
    match item {
        Item::Type(alias) => match &*alias.ty {
            Type::Path(ty) => Some(&ty.path),
            _ => None,
        },
        Item::Const(constant) => path(&constant.expr),
        Item::Fn(function) => match function.block.stmts.as_slice() {
            [Stmt::Expr(expr, _)] => forwarded(expr),
            _ => None,
        },
        _ => None,
    }
}

fn path(expr: &Expr) -> Option<&syn::Path> {
    match expr {
        Expr::Path(p) => Some(&p.path),
        _ => None,
    }
}

fn forwarded(expr: &Expr) -> Option<&syn::Path> {
    match expr {
        Expr::Call(call) => path(&call.func),
        Expr::Await(wait) => forwarded(&wait.base),
        Expr::Return(ret) => forwarded(ret.expr.as_deref()?),
        _ => None,
    }
}

impl FileScan<'_> {
    // Give ordinary src/foo.rs, src/foo/mod.rs and inline modules the same
    // Rust path. The scanner does not resolve imports or crate renames.
    fn module_path(&self) -> String {
        let mut name = self.src.krate.replace('-', "_");
        let file = self
            .src
            .path
            .split_once("/src/")
            .map_or("", |(_, tail)| tail);
        let module = match file {
            "lib.rs" | "main.rs" => "",
            path => path.trim_end_matches(".rs").trim_end_matches("/mod"),
        };
        for part in module
            .split('/')
            .filter(|s| !s.is_empty())
            .chain(self.scope.iter().filter_map(|s| s.strip_prefix("mod ")))
        {
            name.push_str("::");
            name.push_str(part);
        }
        name
    }

    fn record(&mut self, attr: &Attribute, kind: Kind) {
        let pos = attr.span().start();
        self.facts.migrations.push(Entry {
            path: self.src.path.to_owned(),
            line: pos.line,
            column: pos.column,
            kind,
        });
    }

    pub(super) fn migration_item(&mut self, item: &Item) {
        let (attrs, ident, vis) = match item {
            Item::Type(i) => (&i.attrs, &i.ident, &i.vis),
            Item::Const(i) => (&i.attrs, &i.ident, &i.vis),
            Item::Fn(i) => (&i.attrs, &i.sig.ident, &i.vis),
            Item::Use(i) => {
                for attr in &i.attrs {
                    if attr.path().is_ident("deprecated") {
                        self.record(
                            attr,
                            Kind::Invalid("remove the deprecated re-export or use a staged alias"),
                        );
                    }
                }
                self.migration_uses(&i.attrs, |paths| paths.visit_item_use(i));
                return;
            }
            _ => return,
        };
        for attr in attrs.iter().filter(|a| a.path().is_ident("deprecated")) {
            let note = value(&arguments(attr), "note").unwrap_or_default();
            let mut numbers = note
                .split_whitespace()
                .filter_map(|word| issue(word.trim_matches(['(', ')', '.', ','])));
            let kind = match (vis, numbers.next(), numbers.next(), replacement(item)) {
                (Visibility::Public(_), Some(number), None, Some(target)) => Kind::Definition {
                    old: format!("{}::{ident}", self.module_path()),
                    replacement: super::compact(target),
                    issue: number,
                },
                (_, None, _, _) | (_, _, Some(_), _) => {
                    Kind::Invalid("name one retirement issue #N in the deprecated note")
                }
                _ => Kind::Invalid(
                    "use a public type alias, constant path or function forwarding to one replacement",
                ),
            };
            self.record(attr, kind);
        }
        self.migration_uses(attrs, |paths| paths.visit_item(item));
    }

    pub(super) fn migration_uses(&mut self, attrs: &[Attribute], collect: impl Fn(&mut Paths)) {
        for attr in attrs {
            let Some(reason) = expectation(attr) else {
                continue;
            };
            let mut words = reason.split_whitespace();
            let number = words.next().and_then(issue);
            let association = words.next().map(str::to_owned);
            let kind = if let Some(issue) = number
                && words.next().is_none()
            {
                let mut paths = Paths {
                    module: self.module_path(),
                    names: BTreeSet::new(),
                };
                collect(&mut paths);
                Kind::Expectation {
                    issue,
                    association,
                    paths: paths.names,
                }
            } else {
                Kind::Invalid(
                    "give the deprecated expectation a reason of #N or #N old_crate::module::Item",
                )
            };
            self.record(attr, kind);
        }
    }

    // Match by attribute position within this file, even for two on one line.
    // An unsupported annotation must not silently disappear from the ledger.
    pub(super) fn check_migration_target(&mut self, attr: &Attribute) {
        if !attr.path().is_ident("deprecated") && expectation(attr).is_none() {
            return;
        }
        let pos = attr.span().start();
        if Some(pos) == self.external_expectation {
            return;
        }
        if !self
            .facts
            .migrations
            .iter()
            .any(|m| m.line == pos.line && m.column == pos.column)
        {
            self.record(
                attr,
                Kind::Invalid(
                    "mark the alias, constant or forwarding function and each specific use",
                ),
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Paths {
    module: String,
    names: BTreeSet<String>,
}

impl Paths {
    fn insert(&mut self, name: String) {
        let name = if let Some(rest) = name.strip_prefix("crate::") {
            format!("{}::{rest}", self.module.split("::").next().unwrap())
        } else if let Some(rest) = name.strip_prefix("self::") {
            format!("{}::{rest}", self.module)
        } else if name.starts_with("super::") {
            let mut parent = self.module.as_str();
            let mut rest = name.as_str();
            while let Some(tail) = rest.strip_prefix("super::") {
                let Some((outer, _)) = parent.rsplit_once("::") else {
                    return;
                };
                parent = outer;
                rest = tail;
            }
            format!("{parent}::{rest}")
        } else {
            name
        };
        self.names.insert(name);
    }

    fn import(&mut self, prefix: &str, tree: &UseTree) {
        match tree {
            UseTree::Path(p) => self.import(&format!("{prefix}{}::", p.ident), &p.tree),
            UseTree::Name(n) => self.insert(format!("{prefix}{}", n.ident)),
            UseTree::Rename(r) => self.insert(format!("{prefix}{}", r.ident)),
            UseTree::Group(g) => {
                for item in &g.items {
                    self.import(prefix, item);
                }
            }
            UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for Paths {
    fn visit_attribute(&mut self, _: &'ast Attribute) {}

    fn visit_macro(&mut self, _: &'ast syn::Macro) {}

    fn visit_path(&mut self, i: &'ast syn::Path) {
        self.insert(
            i.segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::"),
        );
        visit::visit_path(self, i);
    }

    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        self.import("", &i.tree);
    }
}
