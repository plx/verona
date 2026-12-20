//! Borrow a foreign value and log only its named projections (#1060).

use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{
    Error, Ident, Lifetime, Result, Token, TypeReference, Visibility, braced, ext::IdentExt,
    parenthesized, parse::ParseStream, spanned::Spanned,
};

use crate::{
    binding::{Binding, Request},
    derive::named_body,
    local,
};

mod kw {
    syn::custom_keyword!(fields);
}

fn field(input: ParseStream<'_>) -> Result<Binding> {
    // A view must spell out each extraction, even for a single identifier.
    if !input.peek(Ident) || !input.peek2(Token![=]) {
        return Err(input.error("name each view field explicitly as `name = expression`"));
    }
    input.parse()
}

pub(crate) fn expand(facade: &TokenStream, input: ParseStream<'_>) -> Result<TokenStream> {
    let vis: Visibility = input.parse()?;
    input.parse::<Token![struct]>()?;
    let name: Ident = input.parse()?;
    input.parse::<Token![<]>()?;
    let lifetime: Lifetime = input.parse()?;
    if lifetime.ident == "_" || lifetime.ident == "static" {
        return Err(Error::new(lifetime.span(), "declare a named view lifetime"));
    }
    input.parse::<Token![>]>()?;
    let tuple;
    parenthesized!(tuple in input);
    let held: TypeReference = tuple.parse()?;
    if tuple.peek(Token![,]) {
        tuple.parse::<Token![,]>()?;
    }
    if !tuple.is_empty() || held.mutability.is_some() || held.lifetime.as_ref() != Some(&lifetime) {
        return Err(Error::new_spanned(
            held,
            "a view must hold one shared reference with its declared lifetime",
        ));
    }
    input.parse::<Token![;]>()?;

    input.parse::<kw::fields>()?;
    let argument;
    parenthesized!(argument in input);
    let source: Ident = argument.parse()?;
    if !argument.is_empty() {
        return Err(argument.error("bind the borrowed value to one identifier"));
    }
    let fields;
    braced!(fields in input);
    let bindings = fields.parse_terminated(field, Token![,])?;
    if bindings.is_empty() {
        return Err(fields.error("supply at least one named view field"));
    }
    let mut names = BTreeSet::new();
    for binding in &bindings {
        let key = binding.name.unraw();
        if !names.insert(key.clone()) {
            return Err(Error::new(
                key.span(),
                format!("duplicate view field `{key}`, choose a distinct name"),
            ));
        }
    }

    // The shared structural writer reserves each child before evaluating
    // its expression. The held value itself needs no logging implementation.
    let out = local("out", name.span());
    let children = bindings.iter().map(|binding| {
        let expr = &binding.value.expr;
        let borrow = quote_spanned!(expr.span()=> &(#expr));
        (&binding.name, borrow, &binding.value.request)
    });
    let body = named_body(facade, &out, &name, children);
    let policy = Request::default().declaration(facade);
    Ok(quote! {
        /// A borrowed logging view of the named projections.
        #vis struct #name<#lifetime>(#held);

        impl<#lifetime> #name<#lifetime> {
            /// Borrow the source without evaluating its projections.
            #vis fn new(#source: #held) -> Self {
                Self(#source)
            }
        }

        impl<#lifetime> #facade::Loggable for #name<#lifetime> {
            type Policy = #policy;

            fn write_visible(&self, #out: &mut #facade::Visible<'_>) -> #facade::RenderResult {
                let #source = self.0;
                #body
            }
        }
    })
}

#[cfg(test)]
mod tests;
