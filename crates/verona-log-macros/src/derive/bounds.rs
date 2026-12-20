//! Conditional bounds for included generic fields (#1060).

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{
    Generics, Ident, Path, Type, parse_quote_spanned,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::body;
use crate::{binding::Request, local};

pub(super) struct Bounds<'a> {
    pub(super) generics: Generics,
    owner: &'a Ident,
    helper: Ident,
    next: usize,
}

impl<'a> Bounds<'a> {
    pub(super) fn new(owner: &'a Ident, generics: Generics) -> Self {
        Self {
            generics,
            owner,
            helper: local("field", owner.span()),
            next: 0,
        }
    }

    pub(super) fn writer(
        &mut self,
        facade: &TokenStream,
        ty: &Type,
        request: &Request,
    ) -> TokenStream {
        let mut deps = Dependencies {
            bounds: self,
            generic: false,
            recursive: false,
        };
        deps.visit_type(ty);
        let span = ty.span();
        // Concrete fields are checked at Child::write. Requiring the enclosing
        // impl as its own prerequisite (e.g. Box<Self>) creates a trait cycle.
        if !deps.generic || deps.recursive {
            return body::direct(facade, span, request);
        }

        let index = self.next;
        self.next += 1;
        let helper = &self.helper;
        let request = request.tokens(facade);
        let field = quote_spanned!(span=> #helper<#index, #request>);
        self.generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(span=> #ty: #field));
        quote_spanned!(span=> <_ as #field>::write)
    }

    // Rust can treat two whole-field predicates that differ only by a
    // lifetime as ambiguous. Give each its own index and check the exact
    // field type, keeping the only implementation private to this derive.
    pub(super) fn scope(&self, facade: &TokenStream, implementation: TokenStream) -> TokenStream {
        if self.next == 0 {
            return implementation;
        }
        let helper = &self.helper;
        let child = quote!(#facade::__private::Child);
        let slot = local("slot", self.owner.span());
        let value = local("value", self.owner.span());
        quote! {
            const _: () = {
                trait #helper<const INDEX: ::core::primitive::usize, R> {
                    fn write(#slot: #child<'_, '_>, #value: &Self) -> #facade::RenderResult;
                }
                impl<T, const INDEX: ::core::primitive::usize, R> #helper<INDEX, R> for T
                where
                    T: #facade::Loggable + ?::core::marker::Sized,
                    T::Policy: #facade::policy::Permits<T, R>,
                {
                    fn write(#slot: #child<'_, '_>, #value: &Self) -> #facade::RenderResult {
                        #child::write::<_, R>(#slot, #value)
                    }
                }
                #implementation
            };
        }
    }
}

struct Dependencies<'a> {
    bounds: &'a Bounds<'a>,
    generic: bool,
    recursive: bool,
}

impl Visit<'_> for Dependencies<'_> {
    fn visit_path(&mut self, i: &Path) {
        if let Some(head) = i.segments.first() {
            let params = &self.bounds.generics;
            let parameter = params.type_params().any(|p| p.ident == head.ident)
                || params.const_params().any(|p| p.ident == head.ident);
            self.generic |= parameter;
            self.recursive |= head.ident == "Self"
                || (!parameter
                    && i.segments
                        .last()
                        .is_some_and(|p| p.ident == *self.bounds.owner));
        }
        visit::visit_path(self, i);
    }
}
