//! Bind initial fields and typed late setters to a single native span (#1063).

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::{
    Error, Expr, Ident, LitStr, Result, Token, Type,
    ext::IdentExt,
    parse::{Parse, ParseStream},
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Site, fields, initial, kw, metadata, target};
use crate::{
    binding::{self, Binding, Request},
    local,
};

fn parent(input: ParseStream<'_>) -> Result<Option<Expr>> {
    if !input.peek(kw::parent) || !input.peek2(Token![:]) {
        return Ok(None);
    }
    input.parse::<kw::parent>()?;
    input.parse::<Token![:]>()?;
    let expr = input.parse()?;
    input.parse::<Token![,]>()?;
    Ok(Some(expr))
}

fn create(
    facade: &TokenStream,
    site: &Site,
    parent: Option<&Expr>,
    name: &LitStr,
    fields: &TokenStream,
    setters: &[Setter],
) -> TokenStream {
    let raw = local("span", name.span());
    let result = handle(facade, &raw, setters);
    let tracing = quote!(#facade::__private::tracing);
    let target = &site.target;
    let level = &site.level.tracing;
    let native = |parent: TokenStream| {
        quote! {
            let #raw = #tracing::span!(target: #target, #parent #tracing::Level::#level, #name, #fields);
            #result
        }
    };
    let Some(expr) = parent else {
        return native(TokenStream::new());
    };
    if let Expr::Path(path) = expr
        && path.attrs.is_empty()
        && path.qself.is_none()
        && path.path.is_ident("None")
    {
        return native(quote!(parent: ::core::option::Option::None,));
    }
    // Span IDs belong to a dispatcher. Resolve the parent once, then run
    // the callsite check and create all handles under its dispatcher.
    let id = local("parent", expr.span());
    let call = native(quote!(parent: #id,));
    quote!(#facade::__private::with_parent(#expr, |#id| { #call }))
}

// Never let a later record call choose the type of a previously empty slot.
struct Inferred(Option<Span>);

impl Visit<'_> for Inferred {
    fn visit_type(&mut self, i: &Type) {
        if matches!(i, Type::Infer(_) | Type::ImplTrait(_) | Type::Macro(_)) {
            self.0 = Some(i.span());
        } else {
            visit::visit_type(self, i);
        }
    }

    fn visit_expr(&mut self, i: &Expr) {
        // A direct array length can also infer its value, including via a
        // macro expanding to `_`. Leave inference inside const bodies alone.
        match i {
            Expr::Infer(_) | Expr::Macro(_) => self.0 = Some(i.span()),
            Expr::Group(_) | Expr::Paren(_) => visit::visit_expr(self, i),
            _ => {}
        }
    }
}

struct Setter {
    name: Ident,
    ty: Type,
    request: Request,
}

enum Field {
    Initial(Binding),
    Late(Setter),
}

impl Parse for Field {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        if !binding::named_type(input) {
            return input.parse().map(Self::Initial);
        }
        let name = input.parse()?;
        binding::check_name(&name)?;
        input.parse::<Token![:]>()?;
        let (ty, request) = binding::late(input)?;
        let mut inferred = Inferred(None);
        inferred.visit_type(&ty);
        if let Some(span) = inferred.0 {
            return Err(Error::new(
                span,
                "use a concrete late field type, name a type alias or constant if needed",
            ));
        }
        Ok(Self::Late(Setter { name, ty, request }))
    }
}

impl Field {
    fn name(&self) -> &Ident {
        match self {
            Self::Initial(binding) => &binding.name,
            Self::Late(setter) => &setter.name,
        }
    }
}

impl Setter {
    fn create(&self, facade: &TokenStream, raw: &Ident) -> TokenStream {
        let ty = &self.ty;
        let name = &self.name;
        let key = name.unraw().to_string();
        let request = self.request.tokens(facade);
        let value = local("value", ty.span());
        // The constructor fixes the closure input type. Reuse the ordinary
        // projection on the borrowed value each time this setter is invoked.
        // Group the function path so policy errors point to the declared type.
        quote_spanned! {ty.span()=>
            #name: #facade::__private::late::<#ty>(&#raw, #key, |#value| {
                (#facade::__private::field::<_, #request>)(#facade::current(), #value)
            }),
        }
    }
}

fn handle(facade: &TokenStream, raw: &Ident, setters: &[Setter]) -> TokenStream {
    let span = quote!(#facade::__private::wrap_span(#raw));
    if setters.is_empty() {
        return span;
    }
    // A local item cannot name the caller's generic arguments or lifetimes.
    // Infer each field's exact Late<T> from its initializer instead.
    let schema = local("LateFields", raw.span());
    let fields = local("fields", raw.span());
    let params: Vec<_> = (0..setters.len())
        .map(|index| local(&format!("T{index}"), raw.span()))
        .collect();
    // These declarations are generated items, even when the static field
    // names use wire spelling rather than Rust's snake_case convention.
    let keys = setters.iter().map(|setter| {
        let mut key = setter.name.clone();
        key.set_span(Span::mixed_site().located_at(key.span()));
        key
    });
    let values = setters.iter().map(|setter| setter.create(facade, raw));
    quote! {
        struct #schema<#(#params),*> { #(pub #keys: #params,)* }
        let #fields = #schema { #(#values)* };
        (#span, #fields)
    }
}

pub(crate) fn span(facade: &TokenStream, input: ParseStream<'_>) -> Result<TokenStream> {
    let target = target(input)?;
    let parent = parent(input)?;
    let site = Site::at(input, target)?;
    binding::reject_metadata(input)?;
    let name = metadata(input, "span name")?;
    if input.peek(Token![,]) {
        input.parse::<Token![,]>()?;
        if !input.is_empty() {
            return Err(input.error("start span fields with a semicolon"));
        }
    }
    let tracing = quote!(#facade::__private::tracing);
    let mut native = TokenStream::new();
    let mut setters = Vec::new();
    for field in fields(input, Field::name)? {
        match field {
            Field::Initial(binding) => native.extend(initial(facade, &binding)),
            Field::Late(setter) => {
                let key = setter.name.unraw().to_string();
                native.extend(quote!(#key = #tracing::Empty,));
                setters.push(setter);
            }
        }
    }

    let call = create(facade, &site, parent.as_ref(), &name, &native, &setters);
    Ok(site.checked(facade, &call))
}
