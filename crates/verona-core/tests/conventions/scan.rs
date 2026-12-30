//! The per-file pass (#726): what one parsed file contributes to the rules.
//!
//! [`file`] visits one syntax tree and records plain data, so that worker
//! threads can scan files in parallel (`syn` trees cannot cross threads):
//!
//! - every definition of a type, constant, static or `macro_rules!` macro,
//!   with the items around it, its visibility and whether it is test code;
//! - the `macro_rules!` macros that define a type from an argument, such as
//!   `define_id!` and `string_id!`, and every call to a macro in item
//!   position, so that [`Facts::resolve`] can count the types they generate;
//! - the string literals that R7 looks at;
//! - every field, and every function parameter bound to a plain name, with
//!   the shape of its type and the traits that a field's type derives, which
//!   R1, R2 and R6 look at (#727);
//! - the message of each struct and enum variant whose type derives
//!   `Error`, with its fields and the one that thiserror's `source()`
//!   returns, and every type that implements `Error` by hand, which R8 looks
//!   at (#739, #1185);
//! - what the public functions return, with the type aliases and imports that
//!   say what those types are, which R10 looks at ([`returns`], #790);
//! - every path to a constructor of Tokio's runtime builder, which R11 looks
//!   at (#909), or to `ConfigRoot::new`, which R13 looks at (#770);
//! - every file, object or Git read whose error is dropped, and whether a
//!   comment says why, which R14 looks at ([`absent`], #791).
//!
//! [`ledger`] records migrations before the definition checks skip deprecated
//! items. Literals in attributes, such as doc comments, serde
//! renames and error messages, are not collected, and neither are literals
//! inside `env!`, `option_env!`, `concat!` and `include_*`.

pub(crate) mod absent;
pub(crate) mod ledger;
pub(crate) mod logging;
pub(crate) mod names;
pub(crate) mod returns;

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, Spacing, Span, TokenStream, TokenTree};
use quote::ToTokens as _;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, FnArg, GenericArgument, Item, Lit, Meta, Pat, PathArguments, Token, Type,
    TypeParamBound, Visibility,
};

use crate::rules::{r7, r11, r12, r13};

/// A file as the rules see it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Source<'a> {
    /// The crate whose directory holds the file.
    pub(crate) krate: &'a str,
    /// The file's path from the workspace root, with `/` separators.
    pub(crate) path: &'a str,
}

/// What kind of item a definition is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Struct,
    Enum,
    Union,
    Trait,
    TypeAlias,
    Const,
    Static,
    Macro,
}

impl Kind {
    /// Whether the definition names a type.
    pub(crate) fn is_type(self) -> bool {
        matches!(
            self,
            Self::Struct | Self::Enum | Self::Union | Self::Trait | Self::TypeAlias
        )
    }

    /// Whether the definition is a constant or a static.
    pub(crate) fn is_const(self) -> bool {
        matches!(self, Self::Const | Self::Static)
    }

    fn keyword(self) -> &'static str {
        match self {
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Union => "union",
            Self::Trait => "trait",
            Self::TypeAlias => "type",
            Self::Const => "const",
            Self::Static => "static",
            Self::Macro => "macro_rules!",
        }
    }
}

/// The value of a constant or static.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Value {
    /// A string literal's text.
    Str(String),
    /// Any other expression, as tokens.
    Tokens(String),
}

/// One definition of a type, a constant or static, or a `macro_rules!`
/// macro.
#[derive(Debug, Clone)]
pub(crate) struct Def {
    pub(crate) krate: String,
    pub(crate) path: String,
    pub(crate) line: usize,
    /// The items around it, such as `mod tests::fn helper`; empty at the
    /// top of the file.
    pub(crate) scope: String,
    pub(crate) kind: Kind,
    pub(crate) name: String,
    /// Whether it is plain `pub`. `pub(crate)` and narrower are not.
    pub(crate) public: bool,
    pub(crate) test: bool,
    /// The value of a constant or static.
    pub(crate) value: Option<Value>,
    /// The last path segment of each derived trait.
    pub(crate) derives: Vec<String>,
    /// The macro that generates the type, for a type that a call to a
    /// workspace macro defines.
    pub(crate) generated_by: Option<String>,
}

impl Def {
    /// The definition's item-scoped name, such as `mod tests::struct
    /// TempDir`. It has no line number, so moving code does not change it.
    pub(crate) fn key(&self) -> String {
        let item = format!("{} {}", self.kind.keyword(), self.name);
        if self.scope.is_empty() {
            item
        } else {
            format!("{}::{item}", self.scope)
        }
    }
}

/// A `macro_rules!` macro that defines a type named by one of its
/// arguments: its body has `struct $` or `enum $`.
#[derive(Debug, Clone)]
pub(crate) struct TypeMacro {
    pub(crate) name: String,
    /// Whether the body writes `pub struct $` or `pub enum $`, so that the
    /// type is public whatever the call says.
    pub(crate) always_public: bool,
}

/// A call to a macro in item position, once for each type it may name.
#[derive(Debug, Clone)]
pub(crate) struct MacroCall {
    pub(crate) krate: String,
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) scope: String,
    pub(crate) test: bool,
    /// The last segment of the macro's path, such as `string_id`.
    pub(crate) macro_name: String,
    /// The type that a type-defining macro defines: in the call's part
    /// between top-level `;`s, the first identifier outside any group that
    /// starts with an uppercase letter.
    pub(crate) type_name: String,
    /// `Some(true)` after a plain `pub`, `Some(false)` after `pub(..)`, and
    /// `None` when the call names no visibility.
    pub(crate) public: Option<bool>,
}

/// A string literal that R7 looks at.
#[derive(Debug, Clone)]
pub(crate) struct Literal {
    pub(crate) krate: String,
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) test: bool,
    pub(crate) value: String,
}

/// A type as the rules see it, as plain data. A path keeps only its last
/// segment and that segment's type arguments; lifetimes and const
/// arguments are dropped, and parentheses are looked through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ty {
    /// A path such as `Option<String>`: its last segment and the segment's
    /// type arguments.
    Path(String, Vec<Ty>),
    /// `&T` or `&mut T`.
    Ref(Box<Ty>),
    /// `[T]` or `[T; N]`.
    Slice(Box<Ty>),
    /// `impl A + B`: each trait bound, as a path.
    Impl(Vec<Ty>),
    /// `dyn A + B`: each trait bound, as a path.
    Dyn(Vec<Ty>),
    /// Anything else, such as a tuple or a function pointer.
    Other,
}

impl Ty {
    /// The type inside an `Option`, or the type itself.
    pub(crate) fn unwrap_option(&self) -> &Self {
        match self {
            Self::Path(name, args) if name == "Option" && args.len() == 1 => &args[0],
            _ => self,
        }
    }

    /// Whether it is the path `name` with no type arguments, such as `u64`.
    pub(crate) fn is(&self, name: &str) -> bool {
        matches!(self, Self::Path(n, args) if n == name && args.is_empty())
    }
}

/// What a [`Binding`] binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Binds {
    /// A named field of a struct, an enum variant or a union.
    Field,
    /// A field of a tuple struct or a tuple variant, named by its index.
    TupleField,
    /// A function parameter bound to a plain name, such as `model: &str`.
    Parameter,
}

/// A field, or a function parameter bound to a plain name.
#[derive(Debug, Clone)]
pub(crate) struct Binding {
    pub(crate) krate: String,
    pub(crate) path: String,
    pub(crate) line: usize,
    /// The items around it, such as `impl Catalog::fn get`. A variant's
    /// field is in its variant, such as `enum Event::Run`.
    pub(crate) scope: String,
    pub(crate) binds: Binds,
    /// The name, or a tuple field's index.
    pub(crate) name: String,
    pub(crate) ty: Ty,
    /// The type as written, without the spaces that tokens add.
    pub(crate) text: String,
    /// Whether a field is plain `pub`.
    pub(crate) public: bool,
    /// The last path segment of each trait that a field's type derives;
    /// empty for a parameter.
    pub(crate) derives: Vec<String>,
    pub(crate) test: bool,
}

impl Binding {
    /// Its item-scoped name, such as `impl Catalog::fn get.model`. It has no
    /// line number, so moving code does not change it.
    pub(crate) fn key(&self) -> String {
        format!("{}.{}", self.scope, self.name)
    }

    /// `field` or `parameter`, for messages.
    pub(crate) fn what(&self) -> &'static str {
        match self.binds {
            Binds::Field | Binds::TupleField => "field",
            Binds::Parameter => "parameter",
        }
    }
}

/// The `#[error("..")]` message of a struct or enum variant whose type
/// derives `Error`, which R8 looks at. A variant without a message of its
/// own has the enum's, as thiserror gives it. `#[error(transparent)]` and a
/// message that does not start with a string literal are not recorded.
#[derive(Debug, Clone)]
pub(crate) struct ErrorMessage {
    pub(crate) path: String,
    /// The line of the format string.
    pub(crate) line: usize,
    /// The struct's or variant's item-scoped name, such as
    /// `enum ConfigError::Io` or `mod inner::struct LoadError`.
    pub(crate) key: String,
    pub(crate) test: bool,
    /// The format string.
    pub(crate) format: String,
    /// The names of the attribute's named arguments, such as `x` in
    /// `#[error("{x}", x = ..)]`. The format string's `{x}` means the
    /// argument, not a field.
    pub(crate) named_args: Vec<String>,
    /// The field that `source()` returns, as thiserror picks it: the first
    /// field marked `#[source]` or `#[from]`, otherwise a field named
    /// `source`. A tuple field is named by its index, such as `0`.
    pub(crate) source: Option<String>,
    /// Every field, named as `source` is, with the shape of its type.
    pub(crate) fields: Vec<(String, Ty)>,
}

/// A type that implements `Error` by hand, which R8 counts as an error like
/// one that derives it.
#[derive(Debug, Clone)]
pub(crate) struct ErrorImpl {
    /// The last segment of the type's path.
    pub(crate) name: String,
    pub(crate) test: bool,
}

/// A written path to a constructor that a rule reserves: one of
/// `tokio::runtime::Builder` for R11, or `ConfigRoot::new` for R13.
#[derive(Debug, Clone)]
pub(crate) struct Constructor {
    pub(crate) path: String,
    pub(crate) line: usize,
    /// The items around it, as for a [`Def`].
    pub(crate) scope: String,
    pub(crate) test: bool,
    /// The path as written, such as `Builder::new_multi_thread`.
    pub(crate) name: String,
}

impl Constructor {
    /// The constructors that `reserved` accepts, from every path in a file:
    /// the scan for R9 also reads the tokens of a macro that is not a list
    /// of expressions, such as `proptest!`.
    fn among(sites: &[logging::Site], reserved: fn(&str) -> bool) -> Vec<Self> {
        let sites = sites.iter().filter(|site| site.kind == "path");
        sites
            .filter(|site| reserved(&site.name))
            .map(|site| Self {
                path: site.path.clone(),
                line: site.line,
                scope: site.scope.clone(),
                test: site.test,
                name: site.name.clone(),
            })
            .collect()
    }
}

/// What the scanned files contribute to the rules.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    pub(crate) logging: Vec<logging::Site>,
    /// Manifest and exact edge from Cargo, added once after all files are merged.
    pub(crate) logging_dependencies: Vec<(String, String)>,
    pub(crate) defs: Vec<Def>,
    pub(crate) migrations: Vec<ledger::Entry>,
    pub(crate) type_macros: Vec<TypeMacro>,
    pub(crate) macro_calls: Vec<MacroCall>,
    pub(crate) literals: Vec<Literal>,
    /// The literals of the separate projects that ship with Verona, added
    /// once after all files are merged. Only `R7.reserved` reads them.
    pub(crate) separate_literals: Vec<Literal>,
    pub(crate) bindings: Vec<Binding>,
    pub(crate) error_messages: Vec<ErrorMessage>,
    pub(crate) error_impls: Vec<ErrorImpl>,
    pub(crate) runtime_builders: Vec<Constructor>,
    pub(crate) config_roots: Vec<Constructor>,
    pub(crate) discards: Vec<absent::Discard>,
    pub(crate) signatures: returns::Signatures,
    /// The names each crate's code uses, added as the walk assigns each file
    /// to the crates that compile it, for R12.
    pub(crate) names: names::Names,
    /// Every dependency that a member's manifest declares, for R12.
    pub(crate) dependencies: Vec<r12::Declared>,
    /// Each crate's workspace dependencies, from its manifest rather than
    /// its files: normal and build dependencies, target-specific ones
    /// included. Cargo allows a dev-dependency cycle, so dev-dependencies
    /// are left out.
    pub(crate) deps: BTreeMap<String, BTreeSet<String>>,
}

impl Facts {
    /// Adds one file's facts. When the whole file is test code, so is
    /// everything in it.
    pub(crate) fn extend(&mut self, other: Self, file_is_test: bool) {
        self.logging
            .extend(other.logging.into_iter().map(|mut site| {
                site.test |= file_is_test;
                site
            }));
        // A test can be the last user of a staged alias.
        self.migrations.extend(other.migrations);
        self.defs.extend(other.defs.into_iter().map(|mut d| {
            d.test |= file_is_test;
            d
        }));
        self.type_macros.extend(other.type_macros);
        self.macro_calls
            .extend(other.macro_calls.into_iter().map(|mut c| {
                c.test |= file_is_test;
                c
            }));
        self.literals
            .extend(other.literals.into_iter().map(|mut l| {
                l.test |= file_is_test;
                l
            }));
        self.bindings
            .extend(other.bindings.into_iter().map(|mut b| {
                b.test |= file_is_test;
                b
            }));
        self.error_messages
            .extend(other.error_messages.into_iter().map(|mut m| {
                m.test |= file_is_test;
                m
            }));
        self.error_impls
            .extend(other.error_impls.into_iter().map(|mut e| {
                e.test |= file_is_test;
                e
            }));
        self.runtime_builders
            .extend(other.runtime_builders.into_iter().map(|mut b| {
                b.test |= file_is_test;
                b
            }));
        self.config_roots
            .extend(other.config_roots.into_iter().map(|mut c| {
                c.test |= file_is_test;
                c
            }));
        self.discards
            .extend(other.discards.into_iter().map(|mut d| {
                d.test |= file_is_test;
                d
            }));
        if !file_is_test {
            self.signatures.extend(other.signatures);
        }
    }

    /// Turns each call to a type-defining workspace macro into the
    /// definition it generates, once every file has been added.
    pub(crate) fn resolve(&mut self) {
        for call in std::mem::take(&mut self.macro_calls) {
            let mut macros = self
                .type_macros
                .iter()
                .filter(|m| m.name == call.macro_name)
                .peekable();
            if macros.peek().is_none() {
                continue;
            }
            let always_public = macros.any(|m| m.always_public);
            self.defs.push(Def {
                krate: call.krate,
                path: call.path,
                line: call.line,
                scope: call.scope,
                kind: Kind::Struct,
                name: call.type_name,
                public: call.public.unwrap_or(always_public),
                test: call.test,
                value: None,
                derives: Vec::new(),
                generated_by: Some(call.macro_name),
            });
        }
    }

    /// Scans in-memory sources of `(crate, path, code)`, for the rules'
    /// tests. No file counts as test code as a whole.
    pub(crate) fn from_sources(sources: &[(&str, &str, &str)]) -> Self {
        let mut facts = Self::default();
        for (krate, path, code) in sources {
            let ast = syn::parse_file(code).expect("test source parses");
            facts.extend(file(Source { krate, path }, code, &ast), false);
        }
        facts.resolve();
        facts
    }
}

/// The line a span starts on, counting from 1.
pub(crate) fn line(span: Span) -> usize {
    span.start().line
}

/// Whether attributes make an item test code: `#[cfg(test)]`, a `cfg` that
/// requires `test`, or an attribute named `test`, such as `#[test]` or
/// `#[tokio::test]`.
pub(crate) fn is_test_code(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("cfg") {
            attr.parse_args::<Meta>()
                .is_ok_and(|meta| cfg_requires_test(&meta))
        } else {
            attr.path()
                .segments
                .last()
                .is_some_and(|s| s.ident == "test")
        }
    })
}

fn cfg_requires_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("all") {
                nested.iter().any(cfg_requires_test)
            } else if list.path.is_ident("any") {
                !nested.is_empty() && nested.iter().all(cfg_requires_test)
            } else {
                false
            }
        }
        Meta::NameValue(_) => false,
    }
}

fn is_deprecated(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("deprecated"))
}

/// The last path segment of each trait in `#[derive(..)]`.
fn derives(attrs: &[Attribute]) -> Vec<String> {
    let mut out = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("derive")) {
        if let Ok(paths) =
            attr.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
        {
            out.extend(
                paths
                    .iter()
                    .filter_map(|p| p.segments.last().map(|s| s.ident.to_string())),
            );
        }
    }
    out
}

/// The `#[error(..)]` attribute among `attrs`.
fn error_attr(attrs: &[Attribute]) -> Option<&Attribute> {
    attrs.iter().find(|a| a.path().is_ident("error"))
}

/// The format string of an `#[error("..", args)]` attribute and the names
/// of its named arguments, `name = expr`. `None` for
/// `#[error(transparent)]`, `#[error(fmt = ..)]` and anything else that does
/// not start with a string literal.
fn error_format(attr: &Attribute) -> Option<(syn::LitStr, Vec<String>)> {
    let Meta::List(list) = &attr.meta else {
        return None;
    };
    let mut trees = list.tokens.clone().into_iter().peekable();
    let Some(TokenTree::Literal(first)) = trees.next() else {
        return None;
    };
    let Lit::Str(format) = Lit::new(first) else {
        return None;
    };
    // An argument starts after a comma outside any group. One that starts
    // with `name =` is named. A comma inside generics, such as in
    // `f::<A, B>()`, starts no argument with `name =`.
    let mut named = Vec::new();
    let mut starts_argument = false;
    while let Some(tree) = trees.next() {
        if let TokenTree::Ident(ident) = &tree
            && starts_argument
            && matches!(trees.peek(), Some(TokenTree::Punct(p))
                if p.as_char() == '=' && p.spacing() == Spacing::Alone)
        {
            named.push(ident.to_string());
        }
        starts_argument = matches!(&tree, TokenTree::Punct(p) if p.as_char() == ',');
    }
    Some((format, named))
}

/// The field that thiserror's `source()` returns: the first field marked
/// `#[source]` or `#[from]`, otherwise a field named `source`. A tuple
/// field is named by its index.
fn source_field(fields: &syn::Fields) -> Option<String> {
    let marked = |field: &syn::Field| {
        field
            .attrs
            .iter()
            .any(|a| a.path().is_ident("source") || a.path().is_ident("from"))
    };
    let named_source = |field: &syn::Field| field.ident.as_ref().is_some_and(|i| i == "source");
    let index = fields
        .iter()
        .position(marked)
        .or_else(|| fields.iter().position(named_source))?;
    let field = fields.iter().nth(index)?;
    Some(field_name(index, field))
}

/// A field's name, or a tuple field's index.
fn field_name(index: usize, field: &syn::Field) -> String {
    field
        .ident
        .as_ref()
        .map_or_else(|| index.to_string(), ToString::to_string)
}

fn value(expr: &Expr) -> Value {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Str(s) => Value::Str(s.value()),
            other => Value::Tokens(other.to_token_stream().to_string()),
        },
        other => Value::Tokens(other.to_token_stream().to_string()),
    }
}

/// Whether a macro's string arguments are fixed at compile time, so that
/// R7 skips them.
fn is_compile_time_macro(name: &str) -> bool {
    r7::COMPILE_TIME_MACROS.contains(&name) || name.starts_with("include")
}

/// For each part of a macro call between top-level `;`s, the first
/// identifier outside any group that starts with an uppercase letter, and
/// the visibility written before it in that part. A call that lists several
/// types, as `define_id!` does, names one in each part.
fn macro_type_names(tokens: &TokenStream) -> Vec<(String, usize, Option<bool>)> {
    let mut names = Vec::new();
    let mut public = None;
    let mut part_has_type = false;
    let mut trees = tokens.clone().into_iter().peekable();
    while let Some(tree) = trees.next() {
        match tree {
            TokenTree::Punct(punct) if punct.as_char() == ';' => {
                public = None;
                part_has_type = false;
            }
            TokenTree::Ident(ident) if !part_has_type => {
                let text = ident.to_string();
                if text == "pub" {
                    let restricted = matches!(
                        trees.peek(),
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                    );
                    public = Some(!restricted);
                } else if text.starts_with(|c: char| c.is_ascii_uppercase()) {
                    names.push((text, line(ident.span()), public));
                    part_has_type = true;
                }
            }
            _ => {}
        }
    }
    names
}

/// Expand a grouped import into written paths, keeping aliases at the
/// leaves. A glob identifies its source, not the names it introduces.
fn imports(prefix: &str, tree: &syn::UseTree, each: &mut impl FnMut(String, Option<String>, Span)) {
    use syn::UseTree;
    match tree {
        UseTree::Path(p) => imports(&format!("{prefix}{}::", p.ident), &p.tree, each),
        UseTree::Name(n) => each(format!("{prefix}{}", n.ident), None, n.ident.span()),
        UseTree::Rename(r) => each(
            format!("{prefix}{}", r.ident),
            Some(r.rename.to_string()),
            r.ident.span(),
        ),
        UseTree::Group(g) => {
            for item in &g.items {
                imports(prefix, item, each);
            }
        }
        UseTree::Glob(g) => each(format!("{prefix}*"), None, g.span()),
    }
}

/// Visits one file, `ast`, parsed from `text`. See the module docs.
pub(crate) fn file(src: Source<'_>, text: &str, ast: &syn::File) -> Facts {
    let mut scan = FileScan {
        src,
        external_expectation: ledger::external_expectation(src, ast),
        test: 0,
        scope: Vec::new(),
        enclosing_derives: Vec::new(),
        facts: Facts::default(),
    };
    scan.visit_file(ast);
    scan.absent_marks(text);
    // R9 keeps only its own candidates, so take the constructors first.
    scan.facts.runtime_builders = Constructor::among(&scan.facts.logging, r11::reserves);
    scan.facts.config_roots = Constructor::among(&scan.facts.logging, r13::reserves);
    logging::retain_candidates(&mut scan.facts.logging);
    scan.facts
}

struct FileScan<'a> {
    src: Source<'a>,
    external_expectation: Option<proc_macro2::LineColumn>,
    /// How many enclosing items are test code; above zero means test code.
    test: usize,
    scope: Vec<String>,
    /// What each enclosing struct, enum or union derives, innermost last.
    enclosing_derives: Vec<Vec<String>>,
    facts: Facts,
}

impl FileScan<'_> {
    fn in_test(&self) -> bool {
        self.test > 0
    }

    fn scope(&self) -> String {
        self.scope.join("::")
    }

    /// Enters an item: pushes its scope and notes whether it is test code.
    fn enter(&mut self, attrs: &[Attribute], scope: String) -> bool {
        let test = is_test_code(attrs);
        if test {
            self.test += 1;
        }
        self.scope.push(scope);
        test
    }

    fn leave(&mut self, test: bool) {
        self.scope.pop();
        if test {
            self.test -= 1;
        }
    }

    fn def(
        &mut self,
        kind: Kind,
        ident: &syn::Ident,
        vis: &Visibility,
        attrs: &[Attribute],
        value: Option<Value>,
    ) {
        if is_deprecated(attrs) {
            return;
        }
        self.facts.defs.push(Def {
            krate: self.src.krate.to_owned(),
            path: self.src.path.to_owned(),
            line: line(ident.span()),
            scope: self.scope(),
            kind,
            name: ident.to_string(),
            public: matches!(vis, Visibility::Public(_)),
            test: self.in_test() || is_test_code(attrs),
            value,
            derives: derives(attrs),
            generated_by: None,
        });
    }

    fn binding(
        &mut self,
        binds: Binds,
        name: String,
        span: Span,
        ty: &Type,
        vis: &Visibility,
        attrs: &[Attribute],
    ) {
        let derives = match binds {
            Binds::Parameter => Vec::new(),
            Binds::Field | Binds::TupleField => {
                self.enclosing_derives.last().cloned().unwrap_or_default()
            }
        };
        self.facts.bindings.push(Binding {
            krate: self.src.krate.to_owned(),
            path: self.src.path.to_owned(),
            line: line(span),
            scope: self.scope(),
            binds,
            name,
            ty: shape(ty),
            text: compact(ty),
            public: matches!(vis, Visibility::Public(_)),
            derives,
            test: self.in_test() || is_test_code(attrs),
        });
    }

    /// Records the message of a struct or variant, keyed by `key`, whose
    /// type derives `Error`. `attr` is its `#[error(..)]` attribute, or the
    /// enum's for a variant without one.
    fn error_message(
        &mut self,
        key: String,
        attr: Option<&Attribute>,
        fields: &syn::Fields,
        test: bool,
    ) {
        let Some((format, named_args)) = attr.and_then(error_format) else {
            return;
        };
        self.facts.error_messages.push(ErrorMessage {
            path: self.src.path.to_owned(),
            line: line(format.span()),
            key,
            test: self.in_test() || test,
            format: format.value(),
            named_args,
            source: source_field(fields),
            fields: fields
                .iter()
                .enumerate()
                .map(|(index, field)| (field_name(index, field), shape(&field.ty)))
                .collect(),
        });
    }

    fn literal(&mut self, value: String, span: Span) {
        if r7::is_candidate(&value) {
            self.facts.literals.push(Literal {
                krate: self.src.krate.to_owned(),
                path: self.src.path.to_owned(),
                line: line(span),
                test: self.in_test(),
                value,
            });
        }
    }

    /// Collects string literals from tokens that do not parse as
    /// expressions, skipping compile-time macros such as `concat!(..)`.
    fn scan_tokens(&mut self, tokens: TokenStream) {
        let mut skip_next_group = false;
        let mut previous_ident: Option<String> = None;
        for tree in tokens {
            match tree {
                TokenTree::Group(group) => {
                    if !std::mem::take(&mut skip_next_group) {
                        self.scan_tokens(group.stream());
                    }
                    previous_ident = None;
                }
                TokenTree::Literal(lit) => {
                    if let Lit::Str(s) = Lit::new(lit) {
                        self.literal(s.value(), s.span());
                    }
                    previous_ident = None;
                }
                TokenTree::Punct(punct) => {
                    skip_next_group = punct.as_char() == '!'
                        && previous_ident.as_deref().is_some_and(is_compile_time_macro);
                    previous_ident = None;
                }
                TokenTree::Ident(ident) => previous_ident = Some(ident.to_string()),
            }
        }
    }

    /// Records the types a `macro_rules!` body names literally, such as
    /// `pub enum EventKind`, as definitions in this file.
    fn literal_types_in(&mut self, macro_name: &str, tokens: TokenStream) {
        let mut after_pub = false;
        let mut trees = tokens.into_iter().peekable();
        while let Some(tree) = trees.next() {
            if let TokenTree::Group(group) = &tree {
                self.literal_types_in(macro_name, group.stream());
            }
            let kind = match &tree {
                TokenTree::Ident(i) if i == "struct" => Some(Kind::Struct),
                TokenTree::Ident(i) if i == "enum" => Some(Kind::Enum),
                TokenTree::Ident(i) if i == "union" => Some(Kind::Union),
                TokenTree::Ident(i) if i == "trait" => Some(Kind::Trait),
                _ => None,
            };
            if let (Some(kind), Some(TokenTree::Ident(name))) = (kind, trees.peek()) {
                self.facts.defs.push(Def {
                    krate: self.src.krate.to_owned(),
                    path: self.src.path.to_owned(),
                    line: line(name.span()),
                    scope: format!("macro_rules! {macro_name}"),
                    kind,
                    name: name.to_string(),
                    public: after_pub,
                    test: self.in_test(),
                    value: None,
                    derives: Vec::new(),
                    generated_by: None,
                });
            }
            after_pub = matches!(&tree, TokenTree::Ident(i) if i == "pub");
        }
    }
}

impl<'ast> Visit<'ast> for FileScan<'_> {
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        self.check_migration_target(i);
        self.logging_attribute(i);
    }

    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        self.logging_use(i);
        self.signature_use(i);
        visit::visit_item_use(self, i);
    }

    fn visit_item_extern_crate(&mut self, i: &'ast syn::ItemExternCrate) {
        self.logging_extern(i);
        visit::visit_item_extern_crate(self, i);
    }

    fn visit_path(&mut self, i: &'ast syn::Path) {
        self.logging_path(i);
        visit::visit_path(self, i);
    }

    fn visit_expr_method_call(&mut self, i: &'ast syn::ExprMethodCall) {
        self.logging_method(i);
        self.absent_method(i);
        visit::visit_expr_method_call(self, i);
    }

    fn visit_expr_match(&mut self, i: &'ast syn::ExprMatch) {
        self.absent_match(i);
        visit::visit_expr_match(self, i);
    }

    fn visit_item(&mut self, i: &'ast Item) {
        self.migration_item(i);
        visit::visit_item(self, i);
    }

    fn visit_local(&mut self, i: &'ast syn::Local) {
        self.logging_local(i);
        self.migration_uses(&i.attrs, |paths| paths.visit_local(i));
        visit::visit_local(self, i);
    }

    fn visit_field(&mut self, i: &'ast syn::Field) {
        self.migration_uses(&i.attrs, |paths| paths.visit_field(i));
        visit::visit_field(self, i);
    }

    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        let test = self.enter(&i.attrs, format!("mod {}", i.ident));
        visit::visit_item_mod(self, i);
        self.leave(test);
    }

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.returned_by_fn(i);
        let test = self.enter(&i.attrs, format!("fn {}", i.sig.ident));
        visit::visit_item_fn(self, i);
        self.leave(test);
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.migration_uses(&i.attrs, |paths| paths.visit_impl_item_fn(i));
        let test = self.enter(&i.attrs, format!("fn {}", i.sig.ident));
        visit::visit_impl_item_fn(self, i);
        self.leave(test);
    }

    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        let test = self.enter(&i.attrs, format!("fn {}", i.sig.ident));
        visit::visit_trait_item_fn(self, i);
        self.leave(test);
    }

    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        let name = match &*i.self_ty {
            Type::Path(p) => p
                .path
                .segments
                .last()
                .map_or_else(String::new, |s| s.ident.to_string()),
            other => other.to_token_stream().to_string(),
        };
        let implements_error = i
            .trait_
            .as_ref()
            .and_then(|(path, _)| path.segments.last())
            .is_some_and(|s| s.ident == "Error");
        let test = self.enter(&i.attrs, format!("impl {name}"));
        self.returned_by_impl(i, &name);
        if implements_error {
            self.facts.error_impls.push(ErrorImpl {
                name,
                test: self.in_test(),
            });
        }
        visit::visit_item_impl(self, i);
        self.leave(test);
    }

    fn visit_item_trait(&mut self, i: &'ast syn::ItemTrait) {
        self.def(Kind::Trait, &i.ident, &i.vis, &i.attrs, None);
        let test = self.enter(&i.attrs, format!("trait {}", i.ident));
        self.returned_by_trait(i);
        visit::visit_item_trait(self, i);
        self.leave(test);
    }

    fn visit_item_struct(&mut self, i: &'ast syn::ItemStruct) {
        self.def(Kind::Struct, &i.ident, &i.vis, &i.attrs, None);
        let test = self.enter(&i.attrs, format!("struct {}", i.ident));
        let derives = derives(&i.attrs);
        if derives.iter().any(|d| d == "Error") {
            self.error_message(self.scope(), error_attr(&i.attrs), &i.fields, false);
        }
        self.enclosing_derives.push(derives);
        visit::visit_item_struct(self, i);
        self.enclosing_derives.pop();
        self.leave(test);
    }

    fn visit_item_enum(&mut self, i: &'ast syn::ItemEnum) {
        self.def(Kind::Enum, &i.ident, &i.vis, &i.attrs, None);
        let test = self.enter(&i.attrs, format!("enum {}", i.ident));
        let derives = derives(&i.attrs);
        if derives.iter().any(|d| d == "Error") {
            for variant in &i.variants {
                let attr = error_attr(&variant.attrs).or_else(|| error_attr(&i.attrs));
                let key = format!("{}::{}", self.scope(), variant.ident);
                let test = is_test_code(&variant.attrs);
                self.error_message(key, attr, &variant.fields, test);
            }
        }
        self.enclosing_derives.push(derives);
        visit::visit_item_enum(self, i);
        self.enclosing_derives.pop();
        self.leave(test);
    }

    fn visit_item_union(&mut self, i: &'ast syn::ItemUnion) {
        self.def(Kind::Union, &i.ident, &i.vis, &i.attrs, None);
        let test = self.enter(&i.attrs, format!("union {}", i.ident));
        self.enclosing_derives.push(derives(&i.attrs));
        visit::visit_item_union(self, i);
        self.enclosing_derives.pop();
        self.leave(test);
    }

    fn visit_variant(&mut self, i: &'ast syn::Variant) {
        let test = self.enter(&i.attrs, i.ident.to_string());
        visit::visit_variant(self, i);
        self.leave(test);
    }

    fn visit_fields_named(&mut self, i: &'ast syn::FieldsNamed) {
        for field in &i.named {
            if let Some(ident) = &field.ident {
                let name = ident.to_string();
                self.binding(
                    Binds::Field,
                    name,
                    ident.span(),
                    &field.ty,
                    &field.vis,
                    &field.attrs,
                );
            }
            self.visit_field(field);
        }
    }

    fn visit_fields_unnamed(&mut self, i: &'ast syn::FieldsUnnamed) {
        for (index, field) in i.unnamed.iter().enumerate() {
            self.binding(
                Binds::TupleField,
                index.to_string(),
                field.span(),
                &field.ty,
                &field.vis,
                &field.attrs,
            );
            self.visit_field(field);
        }
    }

    fn visit_fn_arg(&mut self, i: &'ast FnArg) {
        if let FnArg::Typed(typed) = i {
            self.migration_uses(&typed.attrs, |paths| paths.visit_pat_type(typed));
        }
        if let FnArg::Typed(typed) = i
            && let Pat::Ident(pat) = &*typed.pat
        {
            self.binding(
                Binds::Parameter,
                pat.ident.to_string(),
                pat.ident.span(),
                &typed.ty,
                &Visibility::Inherited,
                &typed.attrs,
            );
        }
        visit::visit_fn_arg(self, i);
    }

    fn visit_pat_type(&mut self, i: &'ast syn::PatType) {
        self.logging_parameter(i);
        visit::visit_pat_type(self, i);
    }

    fn visit_expr_call(&mut self, i: &'ast syn::ExprCall) {
        let before = self.facts.logging.len();
        visit::visit_expr_call(self, i);
        self.logging_call(i, before);
    }

    fn visit_item_type(&mut self, i: &'ast syn::ItemType) {
        self.logging_alias(i);
        self.signature_alias(i);
        self.def(Kind::TypeAlias, &i.ident, &i.vis, &i.attrs, None);
        visit::visit_item_type(self, i);
    }

    fn visit_item_const(&mut self, i: &'ast syn::ItemConst) {
        let value = Some(value(&i.expr));
        self.def(Kind::Const, &i.ident, &i.vis, &i.attrs, value);
        let test = self.enter(&i.attrs, format!("const {}", i.ident));
        visit::visit_item_const(self, i);
        self.leave(test);
    }

    fn visit_item_static(&mut self, i: &'ast syn::ItemStatic) {
        let value = Some(value(&i.expr));
        self.def(Kind::Static, &i.ident, &i.vis, &i.attrs, value);
        let test = self.enter(&i.attrs, format!("static {}", i.ident));
        visit::visit_item_static(self, i);
        self.leave(test);
    }

    fn visit_item_macro(&mut self, i: &'ast syn::ItemMacro) {
        let test = is_test_code(&i.attrs);
        if test {
            self.test += 1;
        }
        if i.mac.path.is_ident("macro_rules") {
            if let Some(ident) = &i.ident {
                let body = i.mac.tokens.to_string();
                if body.contains("struct $") || body.contains("enum $") {
                    self.facts.type_macros.push(TypeMacro {
                        name: ident.to_string(),
                        always_public: body.contains("pub struct $") || body.contains("pub enum $"),
                    });
                }
                let public = Visibility::Public(<Token![pub]>::default());
                self.def(Kind::Macro, ident, &public, &i.attrs, None);
                self.literal_types_in(&ident.to_string(), i.mac.tokens.clone());
            }
        } else if let Some(segment) = i.mac.path.segments.last() {
            for (type_name, line, public) in macro_type_names(&i.mac.tokens) {
                self.facts.macro_calls.push(MacroCall {
                    krate: self.src.krate.to_owned(),
                    path: self.src.path.to_owned(),
                    line,
                    scope: self.scope(),
                    test: self.in_test(),
                    macro_name: segment.ident.to_string(),
                    type_name,
                    public,
                });
            }
        }
        let before = self.facts.logging.len();
        visit::visit_item_macro(self, i);
        if let Some(ident) = &i.ident {
            let wrapper = format!("macro {ident}");
            for site in &mut self.facts.logging[before..] {
                if !site.scope.is_empty() {
                    site.scope.push_str("::");
                }
                site.scope.push_str(&wrapper);
            }
        }
        if test {
            self.test -= 1;
        }
    }

    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        self.logging_macro(i);
        let name = i
            .path
            .segments
            .last()
            .map_or_else(String::new, |s| s.ident.to_string());
        if is_compile_time_macro(&name) {
            self.logging_tokens(i.tokens.clone());
            return;
        }
        // Most macros take expressions: visit them like code. Otherwise
        // look at the tokens for string literals.
        if let Ok(exprs) = i.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            for expr in &exprs {
                self.visit_expr(expr);
            }
        } else {
            self.logging_tokens(i.tokens.clone());
            self.scan_tokens(i.tokens.clone());
        }
    }

    fn visit_lit_str(&mut self, i: &'ast syn::LitStr) {
        self.literal(i.value(), i.span());
    }
}

/// The shape of a type, for the rules. See [`Ty`].
fn shape(ty: &Type) -> Ty {
    match ty {
        Type::Path(p) if p.qself.is_none() => path_shape(&p.path),
        Type::Reference(r) => Ty::Ref(Box::new(shape(&r.elem))),
        Type::Slice(s) => Ty::Slice(Box::new(shape(&s.elem))),
        Type::Array(a) => Ty::Slice(Box::new(shape(&a.elem))),
        Type::Paren(p) => shape(&p.elem),
        Type::Group(g) => shape(&g.elem),
        Type::ImplTrait(i) => Ty::Impl(bounds_shape(&i.bounds)),
        Type::TraitObject(o) => Ty::Dyn(bounds_shape(&o.bounds)),
        _ => Ty::Other,
    }
}

/// Each trait bound, as a path.
fn bounds_shape(bounds: &Punctuated<TypeParamBound, Token![+]>) -> Vec<Ty> {
    bounds
        .iter()
        .filter_map(|bound| match bound {
            TypeParamBound::Trait(t) => Some(path_shape(&t.path)),
            _ => None,
        })
        .collect()
}

fn path_shape(path: &syn::Path) -> Ty {
    let Some(last) = path.segments.last() else {
        return Ty::Other;
    };
    let args = match &last.arguments {
        PathArguments::AngleBracketed(args) => args
            .args
            .iter()
            .filter_map(|arg| match arg {
                GenericArgument::Type(ty) => Some(shape(ty)),
                _ => None,
            })
            .collect(),
        PathArguments::None | PathArguments::Parenthesized(_) => Vec::new(),
    };
    Ty::Path(last.ident.to_string(), args)
}

/// Tokens as text, without the spaces that printing tokens adds around
/// `<`, `>`, `&`, `:` and the like.
fn compact(node: &impl quote::ToTokens) -> String {
    let text = node.to_token_stream().to_string();
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' {
            let next = chars.peek().copied().unwrap_or(' ');
            let previous = out.chars().last().unwrap_or(' ');
            if matches!(next, '<' | '>' | ',' | ':' | ')' | ']' | ';')
                || matches!(previous, '<' | '&' | ':' | '(' | '[')
            {
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// A `mod name;` declaration, which the module walk resolves to a file.
#[derive(Debug, Clone)]
pub(crate) struct ModDecl {
    /// The inline modules around it, outermost first.
    pub(crate) inline: Vec<String>,
    pub(crate) name: String,
    /// The `#[path]` attribute's value.
    pub(crate) path: Option<String>,
    pub(crate) test: bool,
    pub(crate) line: usize,
}

/// The `mod name;` declarations in `items`, inline modules included.
pub(crate) fn mod_decls(items: &[Item]) -> Vec<ModDecl> {
    let mut out = Vec::new();
    collect_mods(items, &mut Vec::new(), false, &mut out);
    out
}

fn collect_mods(items: &[Item], inline: &mut Vec<String>, test: bool, out: &mut Vec<ModDecl>) {
    for item in items {
        let Item::Mod(module) = item else { continue };
        let test = test || is_test_code(&module.attrs);
        let name = module.ident.to_string();
        let name = name.strip_prefix("r#").unwrap_or(&name).to_owned();
        if let Some((_, inner)) = &module.content {
            inline.push(name);
            collect_mods(inner, inline, test, out);
            inline.pop();
        } else {
            out.push(ModDecl {
                inline: inline.clone(),
                name,
                path: path_attr(&module.attrs),
                test,
                line: line(module.ident.span()),
            });
        }
    }
}

fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| match &attr.meta {
        Meta::NameValue(nv) if nv.path.is_ident("path") => match &nv.value {
            Expr::Lit(syn::ExprLit {
                lit: Lit::Str(s), ..
            }) => Some(s.value()),
            _ => None,
        },
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::Facts;

    #[test]
    fn the_fields_of_a_test_variant_are_test_code() {
        let code = "pub enum Event {\n    Run { model: String },\n    #[cfg(test)]\n    Probe { model: String },\n    #[cfg(test)]\n    Pair(String, u64),\n}\n";
        let facts = Facts::from_sources(&[("verona-roles", "crates/verona-roles/src/a.rs", code)]);
        let shown: Vec<(String, bool)> = facts.bindings.iter().map(|b| (b.key(), b.test)).collect();
        assert_eq!(
            shown,
            [
                ("enum Event::Run.model".to_owned(), false),
                ("enum Event::Probe.model".to_owned(), true),
                ("enum Event::Pair.0".to_owned(), true),
                ("enum Event::Pair.1".to_owned(), true),
            ]
        );
    }
}
