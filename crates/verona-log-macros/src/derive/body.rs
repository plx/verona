//! Write one struct, enum variant or borrowed view using the shared budget (#1060).

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{Ident, ext::IdentExt, spanned::Spanned};

use crate::{binding::Request, local};

/// Each expression supplies a borrow. Keep it inside the reservation so an
/// exhausted writer never evaluates another view extraction.
pub(crate) fn named_body<'a>(
    facade: &TokenStream,
    out: &Ident,
    label: &Ident,
    children: impl IntoIterator<Item = (&'a Ident, TokenStream, &'a Request)>,
) -> TokenStream {
    let fields = children.into_iter().map(|(key, value, request)| {
        let write = direct(facade, value.span(), request);
        (Some(key), value, write)
    });
    render(facade, out, label, fields)
}

pub(super) fn direct(
    facade: &TokenStream,
    span: proc_macro2::Span,
    request: &Request,
) -> TokenStream {
    let request = request.tokens(facade);
    quote_spanned!(span=> #facade::__private::Child::write::<_, #request>)
}

pub(super) fn render<'a>(
    facade: &TokenStream,
    out: &Ident,
    label: &Ident,
    children: impl Iterator<Item = (Option<&'a Ident>, TokenStream, TokenStream)>,
) -> TokenStream {
    let mut children = children.peekable();
    let (open, close) = match children.peek() {
        Some((Some(_), ..)) => (" { ", " }"),
        Some((None, ..)) => ("(", ")"),
        None => ("", ""),
    };
    let title = format!("{}{open}", label.unraw());
    let child = quote!(#facade::__private::Child);
    let permit = local("permit", label.span());
    let writes = children.enumerate().map(|(index, (key, value, write))| {
        let separator = if index == 0 { "" } else { ", " };
        let prefix = match key {
            Some(key) => format!("{separator}{}: ", key.unraw()),
            None => separator.to_owned(),
        };
        quote! {
            if let ::core::option::Option::Some(#permit) = #child::start(#out, #prefix)? {
                #write(#permit, #value)?;
            }
        }
    });
    let end = (!close.is_empty()).then(|| quote!(#facade::Visible::text(#out, #close)?;));
    quote! {
        #facade::Visible::text(#out, #title)?;
        #(#writes)*
        #end
        ::core::result::Result::Ok(())
    }
}
