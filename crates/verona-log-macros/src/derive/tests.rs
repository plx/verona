//! Declaration syntax and expansion checks independent of a caller (#1060).

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Result};

use super::attrs;
use crate::binding::{Modifier, Strategy};

fn derive(input: &str) -> Result<TokenStream> {
    super::expand(&quote!(::logging), syn::parse_str(input)?)
}

fn rejected(input: &str, expected: &str) {
    let error = derive(input).unwrap_err();
    assert!(
        error.to_string().contains(expected),
        "{input} produced {error}"
    );
}

#[test]
fn only_a_single_positional_field_inherits_by_default() {
    for (declaration, transparent) in [
        ("struct Label(String);", true),
        ("#[loggable(structural)] struct Label(String);", false),
        ("struct Label { text: String }", false),
        (
            "#[loggable(transparent)] struct Label { text: String }",
            true,
        ),
        ("struct Label(String, u32);", false),
        ("struct Label;", false),
    ] {
        let input: DeriveInput = syn::parse_str(declaration).unwrap();
        let Data::Struct(data) = input.data else {
            panic!("expected a struct")
        };
        let (request, inner) = attrs::declaration(&input.attrs, Some(&data.fields)).unwrap();
        assert_eq!(inner.is_some(), transparent, "{declaration}");
        assert!(request.modifier.is_none() && request.strategy.is_none() && !request.reason);
    }
}

#[test]
fn one_request_can_span_attributes_but_not_repeat_an_axis() {
    let input: DeriveInput = syn::parse_str(
        r#"
        #[loggable(reason = "Reviewed identity", correlate)]
        #[loggable(sensitive, transparent,)]
        struct Identity(String);
    "#,
    )
    .unwrap();
    let Data::Struct(data) = input.data else {
        panic!("expected a struct")
    };
    let (request, inner) = attrs::declaration(&input.attrs, Some(&data.fields)).unwrap();
    assert!(inner.is_some() && request.reason);
    assert!(matches!(request.modifier, Some(Modifier::Sensitive)));
    assert!(matches!(request.strategy, Some(Strategy::Correlate)));

    for (keys, diagnostic) in [
        ("private, private", "choose one visibility"),
        ("private, public", "choose one visibility"),
        ("structural, transparent", "choose one mode"),
        ("mask, placeholder", "choose one strategy"),
        ("reason = \"x\", reason = \"x\"", "supply one reason"),
    ] {
        rejected(&format!("#[loggable({keys})] struct Item;"), diagnostic);
    }
    rejected(
        "#[loggable(mask)] #[loggable(mask)] struct Item;",
        "choose one strategy",
    );
}

#[test]
fn handwritten_placeholders_can_depend_on_type_and_const_parameters() {
    let bound = quote!(Self: ::logging::Placeholder).to_string();
    for (declaration, conditional) in [
        ("struct Message;", false),
        ("struct Message<'a> { text: &'a str }", false),
        ("struct Message<T> { value: T }", true),
        ("struct Message<const N: usize> { bytes: [u8; N] }", true),
    ] {
        let tokens = derive(&format!("#[loggable(placeholder)] {declaration}")).unwrap();
        assert_eq!(
            tokens.to_string().contains(&bound),
            conditional,
            "{declaration}"
        );
    }
}

#[test]
fn skipped_members_and_reasons_are_absent_from_the_expansion() {
    let tokens = derive(
        r#"
        enum Event<T> {
            Hidden(#[loggable(skip)] Ignored<T>),
            Visible {
                #[loggable(public, reason = "EXAMPLE_ONLY")]
                label: String,
                #[loggable(skip)]
                token: Ignored<T>,
            },
        }
    "#,
    )
    .unwrap()
    .to_string();
    for omitted in ["Ignored", "token", "EXAMPLE_ONLY"] {
        assert!(!tokens.contains(omitted), "{tokens}");
    }
    assert!(tokens.contains("Hidden") && tokens.contains("label"));
}

#[test]
fn invalid_options_never_silently_fall_back_to_defaults() {
    for (options, diagnostic) in [
        ("", "at least one"),
        ("fallback", "unsupported loggable option"),
        ("skip", "only for fields"),
        ("correlate", "cannot correlate a structure"),
        ("transparent", "one-field struct"),
        ("reason = \" \"", "nonblank"),
        ("reason = EXPLANATION", "string literal"),
        ("reason = (\"label\")", "string literal"),
        ("reason = \"label\" + 1", "expected `,`"),
        ("placeholder = \"value\"", "expected `,`"),
    ] {
        rejected(&format!("#[loggable({options})] struct Item;"), diagnostic);
    }
    for (input, diagnostic) in [
        ("#[loggable] struct Item;", "use #[loggable"),
        ("#[loggable{private}] struct Item;", "use #[loggable"),
        ("union Item { x: u8 }", "cannot derive Loggable for unions"),
        ("enum Item { #[loggable(skip)] X }", "variant attributes"),
        (
            "struct Item(#[loggable(public)] u32);",
            "put transparent overrides",
        ),
        (
            "struct Item { #[loggable(structural)] x: u32 }",
            "only on the type",
        ),
        (
            "struct Item { #[loggable(skip, mask)] x: u32 }",
            "skip must appear alone",
        ),
        (
            "struct Item { #[loggable(private)] #[loggable(skip)] x: u32 }",
            "skip must appear alone",
        ),
    ] {
        rejected(input, diagnostic);
    }
}
