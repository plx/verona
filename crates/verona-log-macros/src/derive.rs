//! Derive structural logging or delegate a one-field wrapper (#1060).

mod attrs;
mod body;
mod bounds;
#[cfg(test)]
mod tests;

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{Data, DeriveInput, Error, Fields, Ident, Result, parse_quote_spanned, spanned::Spanned};

use crate::{binding::Strategy, local, transparent};
pub(crate) use body::named_body;
use bounds::Bounds;

pub(crate) fn expand(facade: &TokenStream, input: DeriveInput) -> Result<TokenStream> {
    let fields = match &input.data {
        Data::Struct(data) => Some(&data.fields),
        Data::Enum(_) | Data::Union(_) => None,
    };
    let (request, inner) = attrs::declaration(&input.attrs, fields)?;
    if let Some(inner) = inner {
        return Ok(transparent::expand(facade, &input, inner, &request));
    }

    let name = &input.ident;
    let out = local("out", name.span());
    let mut bounds = Bounds::new(name, input.generics);
    let body = match &input.data {
        Data::Struct(data) => {
            let (pattern, body) = members(facade, &mut bounds, &out, name, &data.fields)?;
            quote! {
                let Self { #pattern .. } = self;
                #body
            }
        }
        Data::Enum(data) if data.variants.is_empty() => quote!(match *self {}),
        Data::Enum(data) => {
            let mut arms = TokenStream::new();
            for variant in &data.variants {
                attrs::forbid(
                    &variant.attrs,
                    "variant attributes are unsupported, classify the type or its fields",
                )?;
                let label = &variant.ident;
                let (pattern, body) = members(facade, &mut bounds, &out, label, &variant.fields)?;
                arms.extend(quote!(Self::#label { #pattern .. } => { #body },));
            }
            quote!(match self { #arms })
        }
        Data::Union(data) => {
            return Err(Error::new(
                data.union_token.span,
                "cannot derive Loggable for unions",
            ));
        }
    };
    // A handwritten placeholder may depend on the type or const parameters.
    if matches!(request.strategy, Some(Strategy::Placeholder))
        && (bounds.generics.type_params().next().is_some()
            || bounds.generics.const_params().next().is_some())
    {
        bounds
            .generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(name.span()=> Self: #facade::Placeholder));
    }
    // Point missing declaration capabilities at the type, even when no
    // caller has used it yet.
    let policy = request.declaration(facade).into_iter().map(|mut token| {
        token.set_span(name.span());
        token
    });
    let (impl_generics, ty_generics, where_clause) = bounds.generics.split_for_impl();
    Ok(bounds.scope(
        facade,
        quote! {
            #[automatically_derived]
            impl #impl_generics #facade::Loggable for #name #ty_generics #where_clause {
                type Policy = #(#policy)*;

                fn write_visible(&self, #out: &mut #facade::Visible<'_>) -> #facade::RenderResult {
                    #body
                }
            }
        },
    ))
}

// A member pattern works for both named and positional fields. Matching
// the shared borrow gives us the exact field reference without a move.
fn members(
    facade: &TokenStream,
    bounds: &mut Bounds<'_>,
    out: &Ident,
    label: &Ident,
    fields: &Fields,
) -> Result<(TokenStream, TokenStream)> {
    let mut pattern = TokenStream::new();
    let mut children = Vec::new();
    for (index, (member, field)) in fields.members().zip(fields).enumerate() {
        let Some(request) = attrs::field(field)? else {
            continue;
        };
        let write = bounds.writer(facade, &field.ty, &request);
        let binding = local(&format!("field_{index}"), field.ty.span());
        pattern.extend(quote!(#member: #binding,));
        // A spanned block keeps the field type as the diagnostic location
        // without changing the hygiene of the binding inside.
        let value = quote_spanned!(field.ty.span()=> { #binding });
        children.push((field.ident.as_ref(), value, write));
    }
    Ok((
        pattern,
        body::render(facade, out, label, children.into_iter()),
    ))
}
