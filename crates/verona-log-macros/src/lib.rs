//! Checked logging syntax and generation through the caller's facade (#1059).
//!
//! Use the public macros in `verona-log`. Their first token identifies that
//! crate even when a consumer renames the dependency.

mod binding;
mod message;
mod template;

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::{
    Error, Expr, Result, Token,
    parse::{Parse, ParseStream},
};

use binding::Value;
use message::Message;

fn local(name: &str) -> Ident {
    Ident::new(name, Span::mixed_site())
}

fn expand(
    input: proc_macro::TokenStream,
    parse: impl FnOnce(&TokenStream, ParseStream<'_>) -> Result<TokenStream>,
) -> proc_macro::TokenStream {
    use syn::parse::Parser;

    let mut iter = input.into_iter();
    let Some(first) = iter.next() else {
        return Error::new(
            Span::call_site(),
            "invoke the macro through the logging facade",
        )
        .into_compile_error()
        .into();
    };
    let facade = proc_macro::TokenStream::from(first).into();
    let caller = |input: ParseStream<'_>| parse(&facade, input);
    caller
        .parse(iter.collect())
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn render(
    input: ParseStream<'_>,
    facade: &TokenStream,
    body: impl FnOnce(ParseStream<'_>, &Ident) -> Result<TokenStream>,
) -> Result<TokenStream> {
    let context: Expr = input.parse()?;
    input.parse::<Token![,]>()?;
    let cx = local("__verona_context");
    let result = body(input, &cx)?;
    if input.peek(Token![,]) {
        input.parse::<Token![,]>()?;
    }
    Ok(quote!({
        let #cx: &#facade::Context = &(#context);
        #result
    }))
}

/// Implementation of the facade's checked single-value renderer.
#[proc_macro]
pub fn render_as(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, |facade, input| {
        render(input, facade, |input, cx| {
            Ok(Value::parse(input)?.project(facade, cx, false))
        })
    })
}

/// Implementation of the test-support message renderer.
#[proc_macro]
pub fn render_message(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, |facade, input| {
        render(input, facade, |input, cx| {
            Ok(Message::parse(input)?.expand(facade, cx))
        })
    })
}
