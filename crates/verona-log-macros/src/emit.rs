//! Parse the native callsite and keep all projections inside its gate (#1062, #1063).

use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Error, Ident, LitStr, Result, Token,
    ext::IdentExt,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
};

use unicode_general_category::{GeneralCategory, get_general_category};

use crate::{
    binding::{Binding, Projection, reject_metadata},
    message::Message,
    template,
};

mod span;
pub(crate) use span::span;

#[cfg(test)]
mod tests;

mod kw {
    syn::custom_keyword!(target);
    syn::custom_keyword!(parent);
}

/// Validate one token before choosing the backend's spelling.
struct Level {
    tracing: Ident,
    log: Ident,
}

impl Parse for Level {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let span = input.span();
        let expected = || {
            Error::new(
                span,
                "expected a fixed level, use TRACE, DEBUG, INFO, WARN or ERROR",
            )
        };
        if !input.peek(Ident) {
            return Err(expected());
        }
        let tracing: Ident = input.parse()?;
        let name = match tracing.to_string().as_str() {
            "TRACE" => "Trace",
            "DEBUG" => "Debug",
            "INFO" => "Info",
            "WARN" => "Warn",
            "ERROR" => "Error",
            _ => return Err(expected()),
        };
        let log = Ident::new(name, tracing.span());
        Ok(Self { tracing, log })
    }
}

fn target(input: ParseStream<'_>) -> Result<TokenStream> {
    if !input.peek(kw::target) || !input.peek2(Token![:]) {
        return Ok(quote!(::core::module_path!()));
    }
    input.parse::<kw::target>()?;
    input.parse::<Token![:]>()?;
    let literal = metadata(input, "target")?;
    input.parse::<Token![,]>()?;
    Ok(quote!(#literal))
}

fn metadata(input: ParseStream<'_>, what: &str) -> Result<LitStr> {
    let literal = template::literal(input, what)?;
    let value = literal.value();
    if value.trim().is_empty() {
        return Err(Error::new(literal.span(), format!("use a nonblank {what}")));
    }
    // Metadata receives this literal verbatim. Reject controls and line
    // breaks without excluding combining marks in ordinary names.
    if value.chars().any(|ch| {
        matches!(
            get_general_category(ch),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
        )
    }) {
        return Err(Error::new(
            literal.span(),
            format!("choose a {what} without control characters, format codes or line breaks"),
        ));
    }
    Ok(literal)
}

fn fields<F: Parse>(
    input: ParseStream<'_>,
    name: fn(&F) -> &Ident,
) -> Result<Punctuated<F, Token![,]>> {
    if input.is_empty() {
        return Ok(Punctuated::new());
    }
    let start = input.parse::<Token![;]>()?;
    let fields = input.parse_terminated(F::parse, Token![,])?;
    if fields.is_empty() {
        return Err(Error::new(start.span, "supply a field after the semicolon"));
    }
    let mut names = BTreeSet::new();
    for field in &fields {
        let key = name(field).unraw();
        if !names.insert(key.to_string()) {
            return Err(Error::new(
                key.span(),
                format!("duplicate field `{key}`, supply it once"),
            ));
        }
    }
    Ok(fields)
}

struct Site {
    target: TokenStream,
    level: Level,
}

impl Parse for Site {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        Self::at(input, target(input)?)
    }
}

impl Site {
    fn at(input: ParseStream<'_>, target: TokenStream) -> Result<Self> {
        reject_metadata(input)?;
        let level = Level::parse(input)?;
        input.parse::<Token![,]>()?;
        Ok(Self { target, level })
    }

    // An anonymous item forces evaluation even when cargo check sees
    // only a disabled or uninstantiated generic site.
    fn checked(&self, facade: &TokenStream, call: &TokenStream) -> TokenStream {
        let target = &self.target;
        quote!({
            const _: () = #facade::__private::check_target(#target);
            #call
        })
    }
}

fn initial(facade: &TokenStream, binding: &Binding) -> TokenStream {
    let key = binding.name.to_string();
    let field = binding
        .value
        .project(facade, &quote!(#facade::current()), Projection::Field);
    quote!(#key = #facade::__private::Field::native(&#field),)
}

pub(crate) fn event(facade: &TokenStream, input: ParseStream<'_>) -> Result<TokenStream> {
    // The facade supplies one of two prefixes. A caller of event! cannot
    // smuggle a second, implicit level through the explicit form.
    let site = if input.peek(Token![@]) {
        input.parse::<Token![@]>()?;
        Site {
            level: Level::parse(input)?,
            target: target(input)?,
        }
    } else {
        input.parse::<Token![,]>()?;
        Site::parse(input)?
    };
    let parsed = Message::parse(input)?;
    let cx = quote!(#facade::current());
    let mut projected = TokenStream::new();
    for binding in fields(input, |field: &Binding| &field.name)? {
        let key = binding.name.to_string();
        if parsed.has_binding(&key) {
            return Err(Error::new(
                binding.name.span(),
                format!("`{key}` is already a message binding, choose another field name"),
            ));
        }
        projected.extend(initial(facade, &binding));
    }
    let message = parsed.expand(facade, &cx);
    let tracing = quote!(#facade::__private::tracing);
    let target = &site.target;
    let level = &site.level.tracing;
    // Native filtering sees the actual field set. The owned message and
    // field temporaries live until the dispatch call returns. Literal
    // keys also avoid tracing's method calls on stringified identifiers.
    Ok(site.checked(
        facade,
        &quote! {
            #tracing::event!(target: #target, #tracing::Level::#level, {
                "message" = ::std::string::String::as_str(&#message),
                #projected
            });
        },
    ))
}

pub(crate) fn log(facade: &TokenStream, input: ParseStream<'_>) -> Result<TokenStream> {
    let site = Site::parse(input)?;
    let parsed = Message::parse(input)?;
    if input.peek(Token![;]) {
        return Err(input.error("log! is text-only, use event! for structured fields"));
    }
    let message = parsed.expand(facade, &quote!(#facade::current()));
    let log = quote!(#facade::__private::log);
    let target = &site.target;
    let level = &site.level.log;
    Ok(site.checked(
        facade,
        &quote! {
            if #log::log_enabled!(target: #target, #log::Level::#level) {
                #log::log!(target: #target, #log::Level::#level, "{}", #message);
            }
        },
    ))
}
