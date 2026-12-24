//! The crate names that a file's code uses (#911).
//!
//! R12 compares them with the dependencies of each crate that compiles the
//! file. A name is the first segment of a path that has at least two, such as
//! `serde` in `serde::Serialize`. A `use` or an `extern crate` counts with
//! one segment too, because a single name can only be a crate there. Paths in
//! attributes, derives and macro arguments count like any other path.
//!
//! The names are read as written, so most of them are not crates: `Vec` in
//! `Vec::new` is one. The rule looks only for the names it needs.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Ident, TokenStream, TokenTree};
use syn::ext::IdentExt as _;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ImplItem, Item, Meta, Stmt, Token, TraitItem, UseTree};

use super::{cfg_requires_test, is_test_code};

/// Which of a crate's roots reach some code. A dependency section serves one
/// or more of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Area {
    /// `build.rs` and its modules.
    Build,
    /// The library and the binaries.
    Production,
    /// `tests/`, `benches/`, `examples/` and code under `#[cfg(test)]`.
    Test,
}

/// The names one file uses, and whether test code uses them.
pub(crate) type FileNames = BTreeSet<(String, bool)>;

/// The names that each crate's code uses, by the crate's directory name. A
/// file counts for every crate that compiles it.
#[derive(Debug, Default)]
pub(crate) struct Names(BTreeMap<String, BTreeSet<(String, Area)>>);

impl Names {
    /// Adds a file that the roots of `krate` reach in `area`.
    pub(crate) fn add(&mut self, krate: &str, area: Area, file: &FileNames) {
        self.0
            .entry(krate.to_owned())
            .or_default()
            .extend(file.iter().map(|(name, test)| {
                let area = if *test { Area::Test } else { area };
                (name.clone(), area)
            }));
    }

    pub(crate) fn has(&self, krate: &str, name: &str, area: Area) -> bool {
        self.0
            .get(krate)
            .is_some_and(|names| names.contains(&(name.to_owned(), area)))
    }
}

/// Reads the names that a file uses.
pub(crate) fn file(ast: &syn::File) -> FileNames {
    let mut paths = Paths::default();
    paths.scoped(&ast.attrs, |paths| visit::visit_file(paths, ast));
    paths.names
}

#[derive(Default)]
struct Paths {
    /// Whether the code being visited is test code.
    test: bool,
    names: FileNames,
}

impl Paths {
    fn name(&mut self, ident: &Ident) {
        self.names.insert((ident.unraw().to_string(), self.test));
    }

    /// Visits a node that `attrs` belong to.
    fn scoped(&mut self, attrs: &[Attribute], visit: impl FnOnce(&mut Self)) {
        self.within(is_test_code(attrs), visit);
    }

    fn within(&mut self, test: bool, visit: impl FnOnce(&mut Self)) {
        let outer = self.test;
        self.test |= test;
        visit(self);
        self.test = outer;
    }
}

impl<'ast> Visit<'ast> for Paths {
    fn visit_path(&mut self, i: &'ast syn::Path) {
        if i.segments.len() >= 2 {
            self.name(&i.segments[0].ident);
        }
        visit::visit_path(self, i);
    }

    /// The visitor comes here only for the first segment of each path in a
    /// `use`, because no arm visits what follows it.
    fn visit_use_tree(&mut self, i: &'ast UseTree) {
        match i {
            UseTree::Path(path) => self.name(&path.ident),
            UseTree::Name(name) => self.name(&name.ident),
            UseTree::Rename(rename) => self.name(&rename.ident),
            UseTree::Group(_) => visit::visit_use_tree(self, i),
            UseTree::Glob(_) => {}
        }
    }

    fn visit_item_extern_crate(&mut self, i: &'ast syn::ItemExternCrate) {
        self.name(&i.ident);
        visit::visit_item_extern_crate(self, i);
    }

    /// `#[cfg_attr(test, ..)]` applies its attributes to test builds only.
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        let test = i.path().is_ident("cfg_attr")
            && i.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .is_ok_and(|metas| metas.first().is_some_and(cfg_requires_test));
        self.within(test, |paths| visit::visit_attribute(paths, i));
    }

    /// The arguments of a macro or an attribute, or code that `syn` does not
    /// parse.
    fn visit_token_stream(&mut self, i: &'ast TokenStream) {
        let trees: Vec<TokenTree> = i.clone().into_iter().collect();
        for (at, tree) in trees.iter().enumerate() {
            match tree {
                TokenTree::Group(group) => self.visit_token_stream(&group.stream()),
                TokenTree::Ident(ident) if names_a_crate(&trees, at) => self.name(ident),
                _ => {}
            }
        }
    }

    // Each node below can be test code of its own.

    fn visit_item(&mut self, i: &'ast Item) {
        self.scoped(item_attrs(i), |paths| visit::visit_item(paths, i));
    }

    fn visit_impl_item(&mut self, i: &'ast ImplItem) {
        let attrs = match i {
            ImplItem::Const(i) => &i.attrs[..],
            ImplItem::Fn(i) => &i.attrs,
            ImplItem::Type(i) => &i.attrs,
            ImplItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        self.scoped(attrs, |paths| visit::visit_impl_item(paths, i));
    }

    fn visit_trait_item(&mut self, i: &'ast TraitItem) {
        let attrs = match i {
            TraitItem::Const(i) => &i.attrs[..],
            TraitItem::Fn(i) => &i.attrs,
            TraitItem::Type(i) => &i.attrs,
            TraitItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        self.scoped(attrs, |paths| visit::visit_trait_item(paths, i));
    }

    fn visit_field(&mut self, i: &'ast syn::Field) {
        self.scoped(&i.attrs, |paths| visit::visit_field(paths, i));
    }

    fn visit_field_value(&mut self, i: &'ast syn::FieldValue) {
        self.scoped(&i.attrs, |paths| visit::visit_field_value(paths, i));
    }

    fn visit_variant(&mut self, i: &'ast syn::Variant) {
        self.scoped(&i.attrs, |paths| visit::visit_variant(paths, i));
    }

    fn visit_arm(&mut self, i: &'ast syn::Arm) {
        self.scoped(&i.attrs, |paths| visit::visit_arm(paths, i));
    }

    fn visit_stmt(&mut self, i: &'ast Stmt) {
        let attrs = match i {
            Stmt::Local(i) => &i.attrs[..],
            Stmt::Macro(i) => &i.attrs,
            Stmt::Expr(Expr::Block(i), _) => &i.attrs,
            Stmt::Expr(Expr::Call(i), _) => &i.attrs,
            Stmt::Expr(Expr::If(i), _) => &i.attrs,
            Stmt::Expr(Expr::MethodCall(i), _) => &i.attrs,
            Stmt::Item(_) | Stmt::Expr(..) => &[],
        };
        self.scoped(attrs, |paths| visit::visit_stmt(paths, i));
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

/// Whether the identifier at `at` starts a path of two segments or more, or
/// is the single name of a `use` or an `extern crate`.
fn names_a_crate(trees: &[TokenTree], at: usize) -> bool {
    let punct = |i: Option<usize>, c| matches!(i.and_then(|i| trees.get(i)), Some(TokenTree::Punct(p)) if p.as_char() == c);
    let ident = |i: Option<usize>| match i.and_then(|i| trees.get(i)) {
        Some(TokenTree::Ident(ident)) => Some(ident),
        _ => None,
    };
    let back = |n| at.checked_sub(n);
    let single = punct(Some(at + 1), ';') || ident(Some(at + 1)).is_some_and(|i| i == "as");
    if single && ident(back(1)).is_some_and(|i| i == "use") {
        return true;
    }
    if ident(back(1)).is_some_and(|i| i == "crate") && ident(back(2)).is_some_and(|i| i == "extern")
    {
        return true;
    }
    let leads = punct(Some(at + 1), ':') && punct(Some(at + 2), ':');
    // A `::` in front continues a path when a segment comes before it. After
    // anything else, such as `=`, `<` or a keyword, it opens a path from the
    // crate names.
    let follows = punct(back(1), ':') && punct(back(2), ':');
    leads && !(follows && ident(back(3)).is_some_and(is_segment))
}

/// Whether an identifier can be a path's segment: any but the keywords that
/// can stand in front of a path.
fn is_segment(ident: &Ident) -> bool {
    ![
        "as", "break", "const", "dyn", "for", "if", "impl", "in", "let", "match", "mut", "return",
        "use", "where", "while",
    ]
    .iter()
    .any(|keyword| ident == keyword)
}

#[cfg(test)]
mod tests {
    use super::file;

    /// The names that `code` uses in production and in test code.
    fn names(code: &str) -> [Vec<String>; 2] {
        let found = file(&syn::parse_file(code).expect("test source parses"));
        [false, true].map(|test| {
            found
                .iter()
                .filter(|(_, t)| *t == test)
                .map(|(name, _)| name.clone())
                .collect()
        })
    }

    #[test]
    fn every_form_of_a_path_names_its_first_segment() {
        for code in [
            "use dep::Thing;",
            "use {dep::Thing, std::fmt};",
            "use dep;",
            "pub use dep as other;",
            "use ::dep::*;",
            "extern crate dep;",
            "extern crate dep as other;",
            "fn f() { dep::go(); }",
            "fn f() { r#dep::go(); }",
            "fn f(x: Vec<dep::Thing>) {}",
            "impl dep::Go for X {}",
            "fn f() { let _ = <X as dep::Go>::NAME; }",
            "#[dep::main] fn f() {}",
            "#[derive(Clone, dep::Go)] struct X;",
            "#[error(\"{}\", dep::show(.0))] struct X;",
            "#[cfg_attr(unix, dep::main)] fn f() {}",
            "#![dep::inner]",
            "dep::define! {}",
            "fn f() { dep::go!(1); }",
            "fn f() { go!(a, dep::X); }",
            "fn f() { go!(a => ::dep::X); }",
            "fn f() { go!({ dep::from_str::<X>(a) }); }",
            "fn f() { go!(if ::dep::ok() { 1 } else { 2 }); }",
            "fn f() { go!(match ::dep::get() { _ => 1 }); }",
            "fn f() { go!({ while let ::dep::X(a) = b {} }); }",
            "go! { use dep; }",
            "go! { use dep as other; }",
            "go! { extern crate dep; }",
            "go! { impl ::dep::Go for X {} }",
            "macro_rules! m { ($t:ty) => { impl ::dep::Go for $t {} } }",
        ] {
            let [production, test] = names(code);
            assert!(production.contains(&"dep".to_owned()), "{code}");
            assert!(test.is_empty(), "{code}: {test:?}");
        }
    }

    #[test]
    fn other_uses_of_the_word_do_not_name_the_crate() {
        for code in [
            "mod dep; fn dep(dep: u8) { dep; }",
            "use crate::dep::Thing;",
            "use std::{dep::Thing, x::dep};",
            "fn f() { x::dep::go(); ::x::dep::go(); x.dep(); }",
            "fn f() { go!(x::dep::go(), dep, dep: 1, $crate::dep::go()); }",
            "/// dep::go\n#[doc = \"dep::go\"] fn f() { \"dep::go\"; }",
            "#[cfg(feature = \"dep\")] #[dep] fn f() {}",
        ] {
            let [production, test] = names(code);
            assert!(!production.contains(&"dep".to_owned()), "{code}");
            assert!(!test.contains(&"dep".to_owned()), "{code}");
        }
    }

    #[test]
    fn code_that_only_test_builds_compile_is_test_code() {
        for code in [
            "#![cfg(test)] use dep::X;",
            "#[cfg(test)] use dep::X;",
            "#[cfg(all(test, unix))] mod tests { use dep::X; }",
            "#[test] fn f() { dep::go(); }",
            "#[dep::test] async fn f() {}",
            "#[cfg_attr(test, derive(dep::Go))] struct X;",
            "#[cfg(test)] go! { dep::X }",
            "impl X { #[cfg(test)] fn f() { dep::go(); } }",
            "trait X { #[cfg(test)] fn f(x: dep::X); }",
            "struct X { #[cfg(test)] x: dep::X }",
            "enum X { #[cfg(test)] A(dep::X) }",
            "fn f() -> X { X { #[cfg(test)] x: dep::X } }",
            "fn f() { match x { #[cfg(test)] _ => dep::go(), } }",
            "fn f() { #[cfg(test)] let x = dep::go(); }",
            "fn f() { #[cfg(test)] dep::go!(); }",
            "fn f() { #[cfg(test)] dep::go(); }",
            "fn f() { #[cfg(test)] { dep::go(); } }",
            "fn f() { #[cfg(test)] if x { dep::go(); } }",
        ] {
            let [production, test] = names(code);
            assert!(test.contains(&"dep".to_owned()), "{code}");
            assert!(!production.contains(&"dep".to_owned()), "{code}");
        }
        let [production, _] = names("#[cfg(any(test, unix))] use dep::X; #[cfg(test)] mod t {}");
        assert_eq!(production, ["dep"]);
    }
}
