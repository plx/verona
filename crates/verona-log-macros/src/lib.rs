//! Checked logging syntax and declarations (#1059, #1060, #1062, #1063, #1065).
//!
//! Use the [`verona-log` facade and its tested examples](https://github.com/plx/verona/blob/main/crates/verona-log/README.md).
//! A consumer needs only that dependency, even under a different Cargo
//! name. The public wrappers pass their own crate path as the first
//! token. The derive resolves the dependency in the caller's manifest.
//!
//! | Facade entry | Expansion |
//! | --- | --- |
//! | `trace!` through `error!`, `event!` | One native tracing event with a literal message and optional fields. |
//! | `log!` | A checked text record for a plain logger. |
//! | `span!` | A checked interval and, for late declarations, typed setters. |
//! | `#[derive(Loggable)]` | A structural writer or a transparent forwarding implementation. |
//! | `log_view!` | A borrowed representation with explicit field extractions. |
//! | `render_as!` | A checked request for one value without dispatch. |
//! | `render_message!` | The event template parser and projection path with `test-support`. |
//!
//! The parser checks literal syntax, unique explicit bindings, modifier
//! placement and the shape of a reason. Only the presence of the reason
//! survives expansion. The facade checks policies and numeric capabilities
//! against the concrete borrowed types even when a site is disabled.
//! Adding a spelling requires a passing consumer and a diagnostic at the
//! offending source line in `verona-log/tests/ui`.

mod binding;
mod derive;
mod emit;
mod message;
mod template;
mod transparent;
mod view;

use proc_macro_crate::{FoundCrate, crate_name};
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

/// Derive the checked structural representation or a transparent policy.
#[proc_macro_derive(Loggable, attributes(loggable))]
pub fn derive_loggable(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    fn expand_derive(input: syn::DeriveInput) -> Result<TokenStream> {
        let facade = match crate_name("verona-log") {
            Ok(FoundCrate::Itself) => quote!(::verona_log),
            Ok(FoundCrate::Name(name)) => {
                let name = syn::parse_str::<Ident>(&name)
                    .or_else(|_| syn::parse_str::<Ident>(&format!("r#{name}")))?;
                quote!(::#name)
            }
            Err(_) => {
                return Err(Error::new(
                    input.ident.span(),
                    "declare a dependency on `verona-log` to derive Loggable",
                ));
            }
        };
        derive::expand(&facade, input)
    }

    syn::parse(input)
        .and_then(expand_derive)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Implementation of the facade's borrowed view declaration.
#[proc_macro]
pub fn log_view(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, view::expand)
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

/// Implementation of the facade's checked spans and typed late fields.
#[proc_macro]
pub fn span(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, emit::span)
}

/// Implementation of the facade's explicit, text-only log records.
#[proc_macro]
pub fn log(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input, emit::log)
}
