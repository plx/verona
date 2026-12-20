//! Checked logging syntax and generation through the caller's facade (#1059, #1062).
//!
//! Use the public macros in `verona-log`. Their first token identifies that
//! crate even when a consumer renames the dependency.

mod binding;
mod emit;
mod message;
mod template;

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::{
    Error, Expr, Result, Token,
    parse::{Parse, ParseStream},
};

use binding::{Projection, Value};

fn local(name: &str, source: Span) -> Ident {
    // Mixed-site hygiene protects locals. Rust still looks up constants
    // and statics in patterns, so disambiguate with the input location.
    let pos = source.start();
    let name = format!("__verona_log_{name}_{}_{}", pos.line, pos.column);
    Ident::new(&name, Span::mixed_site().located_at(source))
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

fn context(input: ParseStream<'_>) -> Result<Expr> {
    let context = input.parse()?;
    input.parse::<Token![,]>()?;
    Ok(context)
}

/// Implementation of the facade's checked single-value renderer.
#[proc_macro]
pub fn render_as(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, |facade, input| {
        let cx = context(input)?;
        let value = Value::parse(input)?;
        if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
        }
        Ok(value.project(facade, &quote!(&(#cx)), Projection::Text))
    })
}

/// Implementation of the test-support message renderer.
#[cfg(feature = "test-support")]
#[proc_macro]
pub fn render_message(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    use syn::spanned::Spanned;

    expand(input, |facade, input| {
        let context = context(input)?;
        let cx = local("context", context.span());
        let message = message::Message::parse(input)?.expand(facade, &cx);
        Ok(quote!({
            let #cx: &#facade::Context = &(#context);
            #message
        }))
    })
}

/// Implementation of the facade's tracing events, including fixed levels.
#[proc_macro]
pub fn event(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, emit::event)
}

/// Implementation of the facade's explicit, text-only log records.
#[proc_macro]
pub fn log(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, emit::log)
}
