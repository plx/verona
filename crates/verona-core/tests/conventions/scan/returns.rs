//! What the public functions of a file return (#790).
//!
//! R10 reads each return type in full, so this pass keeps more of a type
//! than [`super::shape`] does: whole paths, and the types inside
//! `Future<Output = ..>`, a tuple or a `Fn() -> ..`. It also keeps each type
//! alias and each `use`, so that the rule can tell what a name stands for.
//! Test code is left out.

use syn::punctuated::Punctuated;
use syn::{
    Attribute, GenericArgument, GenericParam, ImplItem, PathArguments, ReturnType, Signature,
    Token, TraitItem, Type, TypeParamBound, Visibility,
};

use super::{FileScan, is_test_code, line};

/// A type as written: a path, such as `std::io::Result`, or a sign for any
/// other form, such as `&`, and the types inside it in order.
#[derive(Debug, Clone)]
pub(crate) struct Written {
    pub(crate) name: String,
    pub(crate) args: Vec<Written>,
}

impl Written {
    pub(crate) fn new(name: &str, args: Vec<Self>) -> Self {
        Self {
            name: name.to_owned(),
            args,
        }
    }
}

/// The return type of a public function, or the error that a trait
/// implementation names.
#[derive(Debug, Clone)]
pub(crate) struct Returned {
    pub(crate) krate: String,
    pub(crate) path: String,
    pub(crate) line: usize,
    /// The item-scoped name, such as `trait PromptClient::fn get`.
    pub(crate) key: String,
    pub(crate) ty: Written,
    /// The type that a trait is implemented for, when `ty` is the `Err` or
    /// `Error` type that the implementation names. Its methods return `ty`
    /// as their error.
    pub(crate) error_of: Option<String>,
}

/// A type alias.
#[derive(Debug, Clone)]
pub(crate) struct Alias {
    pub(crate) krate: String,
    pub(crate) path: String,
    /// The path of its module, such as `verona_commands::registry::mcp`.
    pub(crate) module: String,
    pub(crate) name: String,
    /// Its type parameters, with their defaults.
    pub(crate) params: Vec<(String, Option<Written>)>,
    pub(crate) target: Written,
}

/// A name that a `use` brings into a file, and the path it stands for.
#[derive(Debug, Clone)]
pub(crate) struct Import {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) target: String,
}

/// What the production code of the scanned files contributes to R10.
#[derive(Debug, Default)]
pub(crate) struct Signatures {
    pub(crate) returned: Vec<Returned>,
    pub(crate) aliases: Vec<Alias>,
    pub(crate) imports: Vec<Import>,
}

impl Signatures {
    pub(super) fn extend(&mut self, other: Self) {
        self.returned.extend(other.returned);
        self.aliases.extend(other.aliases);
        self.imports.extend(other.imports);
    }
}

impl FileScan<'_> {
    /// Records a function's return type. The scope is the function's parent.
    fn returned(&mut self, sig: &Signature, attrs: &[Attribute]) {
        let ReturnType::Type(_, ty) = &sig.output else {
            return;
        };
        let item = format!("fn {}", sig.ident);
        self.record_returned(item, line(sig.ident.span()), ty, None, attrs);
    }

    fn record_returned(
        &mut self,
        item: String,
        line: usize,
        ty: &Type,
        error_of: Option<String>,
        attrs: &[Attribute],
    ) {
        if self.in_test() || is_test_code(attrs) {
            return;
        }
        let scope = self.scope();
        self.facts.signatures.returned.push(Returned {
            krate: self.src.krate.to_owned(),
            path: self.src.path.to_owned(),
            line,
            key: if scope.is_empty() {
                item
            } else {
                format!("{scope}::{item}")
            },
            ty: written(ty),
            error_of,
        });
    }

    pub(super) fn returned_by_fn(&mut self, i: &syn::ItemFn) {
        if matches!(i.vis, Visibility::Public(_)) {
            self.returned(&i.sig, &i.attrs);
        }
    }

    /// Records the methods of a public trait. The scope is the trait.
    pub(super) fn returned_by_trait(&mut self, i: &syn::ItemTrait) {
        if !matches!(i.vis, Visibility::Public(_)) {
            return;
        }
        for item in &i.items {
            if let TraitItem::Fn(method) = item {
                self.returned(&method.sig, &method.attrs);
            }
        }
    }

    /// Records an inherent implementation's public methods, or the error
    /// that a trait implementation names. The scope is the implementation,
    /// for the type `name`.
    pub(super) fn returned_by_impl(&mut self, i: &syn::ItemImpl, name: &str) {
        for item in &i.items {
            match item {
                ImplItem::Fn(method)
                    if i.trait_.is_none() && matches!(method.vis, Visibility::Public(_)) =>
                {
                    self.returned(&method.sig, &method.attrs);
                }
                ImplItem::Type(ty)
                    if i.trait_.is_some() && (ty.ident == "Err" || ty.ident == "Error") =>
                {
                    self.record_returned(
                        format!("type {}", ty.ident),
                        line(ty.ident.span()),
                        &ty.ty,
                        Some(name.to_owned()),
                        &ty.attrs,
                    );
                }
                _ => {}
            }
        }
    }

    pub(super) fn signature_alias(&mut self, i: &syn::ItemType) {
        if self.in_test() || is_test_code(&i.attrs) {
            return;
        }
        let params = i.generics.params.iter().filter_map(|param| match param {
            GenericParam::Type(ty) => {
                let default = ty.default.as_ref().map(|(_, default)| written(default));
                Some((ty.ident.to_string(), default))
            }
            GenericParam::Lifetime(_) | GenericParam::Const(_) => None,
        });
        let alias = Alias {
            krate: self.src.krate.to_owned(),
            path: self.src.path.to_owned(),
            module: self.module_path(),
            name: i.ident.to_string(),
            params: params.collect(),
            target: written(&i.ty),
        };
        self.facts.signatures.aliases.push(alias);
    }

    pub(super) fn signature_use(&mut self, i: &syn::ItemUse) {
        if self.in_test() || is_test_code(&i.attrs) {
            return;
        }
        let imports = &mut self.facts.signatures.imports;
        super::imports("", &i.tree, &mut |target, alias, _| {
            // `use a::b::{self}` brings in `b`.
            let target = target.strip_suffix("::self").unwrap_or(&target);
            let leaf = target.rsplit("::").next().unwrap_or(target);
            imports.push(Import {
                path: self.src.path.to_owned(),
                name: alias.unwrap_or_else(|| leaf.to_owned()),
                target: target.to_owned(),
            });
        });
    }
}

fn written(ty: &Type) -> Written {
    match ty {
        Type::Path(p) => path(&p.path),
        Type::Reference(r) => Written::new("&", vec![written(&r.elem)]),
        Type::Slice(s) => Written::new("[]", vec![written(&s.elem)]),
        Type::Array(a) => Written::new("[]", vec![written(&a.elem)]),
        Type::Tuple(t) => Written::new("()", t.elems.iter().map(written).collect()),
        Type::Paren(p) => written(&p.elem),
        Type::Group(g) => written(&g.elem),
        Type::FnPtr(f) => Written::new("fn", output(&f.output)),
        Type::ImplTrait(i) => Written::new("impl", bounds(&i.bounds)),
        Type::TraitObject(o) => Written::new("dyn", bounds(&o.bounds)),
        _ => Written::new("_", Vec::new()),
    }
}

fn bounds(bounds: &Punctuated<TypeParamBound, Token![+]>) -> Vec<Written> {
    bounds
        .iter()
        .filter_map(|bound| match bound {
            TypeParamBound::Trait(t) => Some(path(&t.path)),
            _ => None,
        })
        .collect()
}

/// What a function pointer or a `Fn() -> ..` returns.
fn output(output: &ReturnType) -> Vec<Written> {
    match output {
        ReturnType::Type(_, ty) => vec![written(ty)],
        ReturnType::Default => Vec::new(),
    }
}

fn path(path: &syn::Path) -> Written {
    let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let args = match path.segments.last().map(|s| &s.arguments) {
        Some(PathArguments::AngleBracketed(args)) => args
            .args
            .iter()
            .filter_map(|arg| match arg {
                GenericArgument::Type(ty) => Some(written(ty)),
                GenericArgument::AssocType(assoc) => Some(written(&assoc.ty)),
                _ => None,
            })
            .collect(),
        Some(PathArguments::Parenthesized(args)) => output(&args.output),
        Some(PathArguments::None) | None => Vec::new(),
    };
    Written::new(&names.join("::"), args)
}
