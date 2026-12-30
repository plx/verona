//! Derive a transparent declaration without re-applying the child's
//! visibility on a path the wrapper has already approved (#1060).

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{DeriveInput, Field, parse_quote};

use crate::{
    binding::{Request, Strategy},
    local,
};

pub(crate) fn expand(
    facade: &TokenStream,
    input: &DeriveInput,
    field: &Field,
    request: &Request,
) -> TokenStream {
    let name = &input.ident;
    let ty = &field.ty;
    let (declaration, arguments, constraints) = input.generics.split_for_impl();
    let member = field
        .ident
        .as_ref()
        .map_or_else(|| quote!(0), |id| quote!(#id));
    let policy = quote!(#facade::policy);
    let helpers = quote!(#facade::__private);
    let loggable = quote!(#facade::Loggable);
    let out = local("out", name.span());
    let inner = local("Inner", name.span());
    let source = local("Source", name.span());
    let change = request.tokens(facade);

    // Constrain an extra parameter through a private associated type. The
    // public impl can then describe a wrapper without naming a private
    // field type in the signature of its associated policy.
    let mut generics = input.generics.clone();
    generics
        .params
        .push(parse_quote!(#inner: #loggable + ?::core::marker::Sized));
    let predicates = &mut generics.make_where_clause().predicates;
    predicates.push(parse_quote!(Self: #source<Value = #inner>));

    let forwarding = matches!(request.strategy, None | Some(Strategy::Mask));
    let marker = if !forwarding {
        // This declaration asks the domain type for a replacement of its
        // own. Prove that adding one is permitted on the source.
        predicates.push(parse_quote!(
            <<#inner as #loggable>::Policy as #policy::Permits<#inner, #policy::Inherit>>::Applied:
                #helpers::NewStrategy<#inner, #change>
        ));
        let declared = quote!(#helpers::Declared<#inner, #change>);
        predicates.push(parse_quote!(#declared: #policy::Policy<Self>));
        declared
    } else if request.modifier.is_none() && request.strategy.is_none() {
        predicates.push(parse_quote!(Self: #helpers::Inner<#inner>));
        quote!(#helpers::Through<#inner>)
    } else {
        let declared = quote!(#helpers::Through<#inner, #change>);
        predicates.push(parse_quote!(#declared: #policy::Policy<Self>));
        declared
    };

    // Check a concrete declaration immediately, even when its first log
    // call is in another crate or it has no callers.
    let concrete = input.generics.type_params().next().is_none()
        && input.generics.const_params().next().is_none();
    let check = concrete.then(|| {
        let span = name.span();
        let lifetimes = input
            .generics
            .lifetimes()
            .map(|_| quote_spanned!(span=> '_));
        let ty = quote_spanned!(span=> #name<#(#lifetimes),*>);
        quote! {
            fn approved<T: #loggable + ?::core::marker::Sized>() {}
            let _ = approved::<#ty>;
        }
    });
    let (implementation, _, bounds) = generics.split_for_impl();
    quote! {
        const _: () = {
            trait #source {
                type Value: ?::core::marker::Sized;
                fn value(&self) -> &Self::Value;
            }
            impl #declaration #source for #name #arguments #constraints {
                type Value = #ty;

                fn value(&self) -> &Self::Value {
                    &self.#member
                }
            }
            impl #declaration #helpers::Inner<#ty> for #name #arguments #constraints {
                fn inner(&self, _: #helpers::AccessToken<Self>) -> &#ty {
                    <Self as #source>::value(self)
                }
            }
            impl #implementation #loggable for #name #arguments #bounds {
                type Policy = #marker;

                fn write_visible(&self, #out: &mut #facade::Visible<'_>) -> #facade::RenderResult {
                    <#inner as #loggable>::write_visible(<Self as #source>::value(self), #out)
                }
            }
            #check
        };
    }
}
