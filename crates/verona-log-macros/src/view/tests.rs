//! Check the exact borrowed-view grammar and generated interface (#1060).

use proc_macro2::TokenStream;
use quote::{ToTokens, quote};
use syn::{ImplItem, Item, Result, Visibility, parse::Parser};

fn expand(tokens: TokenStream) -> Result<TokenStream> {
    let parser = |input: syn::parse::ParseStream<'_>| super::expand(&quote!(::facade), input);
    parser.parse2(tokens)
}

#[test]
fn only_the_view_and_constructor_take_the_declared_visibility() {
    for vis in [quote!(), quote!(pub(crate)), quote!(pub)] {
        let tokens = expand(quote! {
            #vis struct ResponseSummary<'src>(&'src http::Response<()>);
            fields(response) {
                status = response.status().as_u16(),
                version = public!(response.version(), "reviewed version labels"),
            }
        })
        .unwrap();
        assert!(!tokens.to_string().contains("reviewed version labels"));
        let syntax = syn::parse2::<syn::File>(tokens).unwrap();
        let [
            Item::Struct(view),
            Item::Impl(inherent),
            Item::Impl(loggable),
        ] = &syntax.items[..]
        else {
            panic!("expected just a wrapper, constructor and logging implementation");
        };
        assert_eq!(view.vis.to_token_stream().to_string(), vis.to_string());
        assert_eq!(view.fields.len(), 1);
        let held = view.fields.iter().next().unwrap();
        assert!(matches!(held.vis, Visibility::Inherited));
        let [ImplItem::Fn(new)] = &inherent.items[..] else {
            panic!("expected just a constructor");
        };
        assert_eq!(new.sig.ident, "new");
        assert_eq!(new.vis.to_token_stream().to_string(), vis.to_string());
        assert!(loggable.generics.where_clause.is_none());
    }
}

#[test]
fn require_one_shared_borrow_tied_to_the_declared_lifetime() {
    for declaration in [
        quote!(Summary<'a>(Foreign)),
        quote!(Summary<'a>(pub &'a Foreign)),
        quote!(Summary<'a>(&Foreign)),
        quote!(Summary<'a>(&'other Foreign)),
        quote!(Summary<'a>(&'a mut Foreign)),
        quote!(Summary<'a>(&'a Foreign, &'a Other)),
        quote!(Summary<'a, 'b>(&'a Foreign)),
        quote!(Summary<'_>(&'_ Foreign)),
        quote!(Summary<'static>(&'static Foreign)),
    ] {
        assert!(
            expand(quote! {
                struct #declaration;
                fields(value) { status = value.status() }
            })
            .is_err(),
            "accepted {declaration}"
        );
    }
}

#[test]
fn reject_implicit_duplicate_or_malformed_extractions() {
    for fields in [
        quote!(fields(value) {}),
        quote!(fields((value)) { status = value.status() }),
        quote!(fields(value, other) { status = value.status() }),
        quote!(fields(value) { value }),
        quote!(fields(value) { private!(value) }),
        quote!(fields(value) { value.status() }),
        quote!(fields(value) { status = value.status(), r#status = 1 }),
        quote!(fields(value) { message = value.status() }),
        quote!(fields(value) { status = ?value.status() }),
        quote!(fields(value) { status = public!(value.status(), " ") }),
        quote!(fields(value) { status = private!(sensitive!(value.status())) }),
        quote!(fields(value) { status = value.status() } extra),
    ] {
        assert!(
            expand(quote! {
                struct Summary<'a>(&'a Foreign);
                #fields
            })
            .is_err(),
            "accepted {fields}"
        );
    }
}
