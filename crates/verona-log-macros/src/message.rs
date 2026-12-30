//! Resolve each slot to one explicit binding before generating code (#1059).

use std::collections::BTreeMap;

use proc_macro2::TokenStream;
use quote::{ToTokens, quote, quote_spanned};
use syn::{
    Error, Ident, Result, Token,
    parse::{Parse, ParseStream},
};

use crate::{
    binding::{Binding, Projection, reject_metadata},
    local,
    template::{self, Kind, Piece},
};

struct Argument {
    binding: Binding,
    local: Ident,
    numeric: bool,
}

pub(crate) struct Message {
    buffer: Ident,
    arguments: Vec<Argument>,
    pieces: Vec<Piece>,
    names: BTreeMap<String, usize>,
}

impl Parse for Message {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        reject_metadata(input)?;
        let literal = template::literal(input, "message template")?;
        if !input.is_empty() && !input.peek(Token![,]) && !input.peek(Token![;]) {
            return Err(input.error("expected one string literal followed by named bindings"));
        }
        let pieces = template::parse(&literal)?;
        let mut names = BTreeMap::new();
        let mut args = Vec::new();
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() || input.peek(Token![;]) {
                break;
            }
            let binding: Binding = input.parse()?;
            let name = binding.name.to_string();
            if names.insert(name.clone(), args.len()).is_some() {
                return Err(Error::new(
                    binding.name.span(),
                    format!("duplicate binding `{name}`, use one binding for all occurrences"),
                ));
            }
            let slot = local(&format!("slot_{}", args.len()), binding.name.span());
            args.push(Argument {
                binding,
                local: slot,
                numeric: false,
            });
        }
        let mut used = vec![false; args.len()];
        for piece in &pieces {
            if let Piece::Slot { name, directive } = piece {
                let Some(&i) = names.get(name) else {
                    return Err(Error::new(
                        literal.span(),
                        format!("missing binding for `{name}`, add `, {name}` to the call"),
                    ));
                };
                used[i] = true;
                args[i].numeric |= directive.is_some();
            }
        }
        for (arg, used) in args.iter().zip(used) {
            if !used {
                let id = &arg.binding.name;
                return Err(Error::new(
                    id.span(),
                    format!("unused binding `{id}`, remove it or add a slot"),
                ));
            }
        }

        Ok(Self {
            buffer: local("message", literal.span()),
            arguments: args,
            pieces,
            names,
        })
    }
}

impl Message {
    pub(crate) fn has_binding(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    pub(crate) fn expand(&self, facade: &TokenStream, cx: &impl ToTokens) -> TokenStream {
        let buffer = quote!(#facade::__private::Message);
        let message = &self.buffer;
        let bindings = self.arguments.iter().map(|arg| {
            let slot = &arg.local;
            let kind = if arg.numeric {
                Projection::Number
            } else {
                Projection::Text
            };
            let projection = arg.binding.value.project(facade, cx, kind);
            let span = arg.binding.name.span();
            quote_spanned!(span=> let #slot = #projection;)
        });
        // Always use qualified calls. A caller's by-value extension method
        // can outrank an inherent method taking a reference.
        let fragments = self.pieces.iter().map(|piece| {
            let (name, directive) = match piece {
                Piece::Text(text) => return quote!(#buffer::literal(&mut #message, #text);),
                Piece::Slot { name, directive } => (name, directive),
            };
            let arg = &self.arguments[self.names[name]];
            let slot = &arg.local;
            let span = arg.binding.name.span();
            if !arg.numeric {
                return quote!(#buffer::push(&mut #message, &#slot););
            }
            let spec = directive.as_ref().map_or("{}", |d| d.format.as_str());
            let value = match directive.as_ref().map(|d| &d.kind) {
                Some(Kind::Integer) => {
                    quote_spanned!(span=> <#facade::__private::Number<_>>::integer(&#slot))
                }
                Some(Kind::Float) => {
                    quote_spanned!(span=> <#facade::__private::Number<_>>::float(&#slot))
                }
                Some(Kind::Numeric) | None => quote!(#slot),
            };
            quote_spanned!(span=>
                if #buffer::active(&#message) {
                    #buffer::push(&mut #message, &::std::format!(#spec, #value));
                }
            )
        });
        quote!({
            #(#bindings)*
            let mut #message = <#buffer as ::core::default::Default>::default();
            #(#fragments)*
            #buffer::finish(#message)
        })
    }
}
