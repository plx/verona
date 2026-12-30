//! One binding grammar for rendering and emission (#1059, #1063).
//!
//! Preserve the caller's expression and spans. Reduce a checked reason
//! literal to a bit here, before generating any runtime code.

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, quote, quote_spanned};
use syn::{
    Error, Expr, Ident, Macro, MacroDelimiter, Result, Token, Type,
    ext::IdentExt,
    parse::{Parse, ParseStream},
    spanned::Spanned,
};

use crate::template::literal;

pub(crate) struct Binding {
    pub(crate) name: Ident,
    pub(crate) value: Value,
}

pub(crate) struct Value {
    pub(crate) expr: Expr,
    pub(crate) request: Request,
}

#[derive(Clone, Copy)]
pub(crate) enum Projection {
    Text,
    Number,
    Field,
}

#[derive(Clone, Copy)]
pub(crate) enum Modifier {
    Public,
    Private,
    Sensitive,
    Fallback,
}

impl Modifier {
    pub(crate) fn parse(ident: &Ident) -> Option<Self> {
        match ident.to_string().as_str() {
            "public" => Some(Self::Public),
            "private" => Some(Self::Private),
            "sensitive" => Some(Self::Sensitive),
            "fallback" => Some(Self::Fallback),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Strategy {
    Mask,
    Placeholder,
    Correlate,
}

impl Strategy {
    pub(crate) fn parse(ident: &Ident) -> Option<Self> {
        match ident.to_string().as_str() {
            "mask" => Some(Self::Mask),
            "placeholder" => Some(Self::Placeholder),
            "correlate" => Some(Self::Correlate),
            _ => None,
        }
    }
}

pub(crate) fn reason(input: ParseStream<'_>) -> Result<()> {
    let reason = literal(input, "reason")?;
    if reason.value().trim().is_empty() {
        return Err(Error::new(
            reason.span(),
            "supply a nonblank string literal reason",
        ));
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Request {
    pub(crate) modifier: Option<Modifier>,
    pub(crate) strategy: Option<Strategy>,
    pub(crate) reason: bool,
}

impl Request {
    fn axes(&self, policy: &TokenStream, declaration: bool) -> (TokenStream, TokenStream) {
        let visibility = match self.modifier {
            Some(Modifier::Public) => quote!(#policy::Public),
            Some(Modifier::Private) => quote!(#policy::Private),
            Some(Modifier::Sensitive) => quote!(#policy::Sensitive),
            None if declaration => quote!(#policy::Public),
            Some(Modifier::Fallback) | None => quote!(#policy::Keep),
        };
        let strategy = match self.strategy {
            Some(Strategy::Mask) => quote!(#policy::Mask),
            Some(Strategy::Placeholder) => quote!(#policy::Fixed),
            Some(Strategy::Correlate) => quote!(#policy::Correlate),
            None if declaration || matches!(self.modifier, Some(Modifier::Sensitive)) => {
                quote!(#policy::Mask)
            }
            None => quote!(#policy::Keep),
        };
        (visibility, strategy)
    }

    pub(crate) fn declaration(&self, facade: &TokenStream) -> TokenStream {
        let policy = quote!(#facade::policy);
        let (visibility, strategy) = self.axes(&policy, true);
        quote!(#policy::Rules<#visibility, #strategy>)
    }

    pub(crate) fn tokens(&self, facade: &TokenStream) -> TokenStream {
        let policy = quote!(#facade::policy);
        let (visibility, strategy) = self.axes(&policy, false);
        let reason = if self.reason {
            quote!(#policy::WithReason)
        } else {
            quote!(#policy::NoReason)
        };
        quote!(#policy::Request<#visibility, #strategy, #reason>)
    }
}

// Look through parentheses, blocks and unexpanded macro arguments too.
// A macro in a qualified path is ordinary Rust, even if it has the same name.
fn reject_nested(tokens: TokenStream) -> Result<()> {
    let mut tokens = tokens.into_iter().peekable();
    let mut colons = 0;
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) => reject_nested(group.stream())?,
            TokenTree::Punct(p) if p.as_char() == ':' => {
                colons += 1;
                continue;
            }
            TokenTree::Ident(id)
                if colons < 2
                    && Modifier::parse(&id).is_some()
                    && matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '!')
                    && matches!(tokens.clone().nth(1), Some(TokenTree::Group(_))) =>
            {
                return Err(Error::new(
                    id.span(),
                    "do not nest or chain modifiers, combine changes in one outer modifier",
                ));
            }
            _ => {}
        }
        colons = 0;
    }
    Ok(())
}

fn comma(input: ParseStream<'_>) -> Result<bool> {
    if !input.is_empty() {
        input.parse::<Token![,]>()?;
    }
    Ok(!input.is_empty())
}

fn modified<T: Parse + ToTokens>(
    input: ParseStream<'_>,
    modifier: Modifier,
    span: Span,
) -> Result<(T, Request)> {
    let subject: T = input.parse()?;
    reject_nested(subject.to_token_stream())?;
    let mut request = Request {
        modifier: Some(modifier),
        ..Request::default()
    };
    let mut more = comma(input)?;
    if more && input.peek(Ident) {
        let id: Ident = input.parse()?;
        request.strategy = Some(Strategy::parse(&id).ok_or_else(|| {
            Error::new(
                id.span(),
                "use strategy mask, placeholder or correlate, or a string literal reason",
            )
        })?);
        more = comma(input)?;
    }
    if matches!(modifier, Modifier::Fallback) && request.strategy.is_none() {
        return Err(Error::new(
            span,
            "fallback! needs a strategy (mask, placeholder or correlate)",
        ));
    }
    if more {
        reason(input)?;
        request.reason = true;
        if comma(input)? {
            return Err(
                input.error("supply one strategy and one final string literal reason at most")
            );
        }
    }
    Ok((subject, request))
}

// A late declaration binds a type where an initial field binds an expression.
// Parse the full subject first so a chained or grouped modifier cannot hide.
fn annotated<T: Parse + ToTokens>(
    input: ParseStream<'_>,
    invocation: fn(&T) -> Option<(&Macro, bool)>,
) -> Result<(T, Request)> {
    if input.peek(Token![?]) || input.peek(Token![%]) {
        return Err(input.error("raw value adapters are forbidden, bind a Loggable value directly"));
    }
    let subject: T = input.parse()?;
    if let Some((call, plain)) = invocation(&subject)
        && let Some(id) = call.path.get_ident()
        && let Some(modifier) = Modifier::parse(id)
    {
        if !plain || !matches!(call.delimiter, MacroDelimiter::Paren(_)) {
            return Err(Error::new(
                id.span(),
                "use one unqualified modifier with parentheses",
            ));
        }
        return call.parse_body_with(|body: ParseStream<'_>| modified(body, modifier, id.span()));
    }
    reject_nested(subject.to_token_stream())?;
    Ok((subject, Request::default()))
}

impl Parse for Value {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let (expr, request) = annotated(input, |expr| match expr {
            Expr::Macro(call) => Some((&call.mac, call.attrs.is_empty())),
            _ => None,
        })?;
        Ok(Self { expr, request })
    }
}

pub(crate) fn late(input: ParseStream<'_>) -> Result<(Type, Request)> {
    annotated(input, |ty| match ty {
        Type::Macro(call) => Some((&call.mac, call.attrs.is_empty())),
        _ => None,
    })
}

pub(crate) fn named_type(input: ParseStream<'_>) -> bool {
    input.peek(Ident) && input.peek2(Token![:]) && !input.peek2(Token![::])
}

/// A single colon would introduce native metadata. Qualified paths and
/// ordinary field names such as `level = count` remain available.
pub(crate) fn reject_metadata(input: ParseStream<'_>) -> Result<()> {
    if named_type(input) {
        return Err(input.error(
            "metadata overrides are forbidden, use a leading literal target or a named binding",
        ));
    }
    Ok(())
}

pub(crate) fn check_name(name: &Ident) -> Result<()> {
    if name.unraw() == "message" {
        return Err(Error::new(
            name.span(),
            "`message` is reserved, choose another binding name",
        ));
    }
    Ok(())
}

impl Parse for Binding {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        reject_metadata(input)?;
        let explicit: Option<Ident> = if input.peek(Ident) && input.peek2(Token![=]) {
            let id = input.parse()?;
            input.parse::<Token![=]>()?;
            Some(id)
        } else {
            None
        };
        let value: Value = input.parse()?;
        let name = if let Some(name) = explicit {
            name
        } else if let Expr::Path(path) = &value.expr
            && path.attrs.is_empty()
            && path.qself.is_none()
            && let Some(name) = path.path.get_ident()
        {
            name.clone()
        } else {
            return Err(Error::new(
                value.expr.span(),
                "give the expression an explicit name or apply an unqualified modifier to one identifier",
            ));
        };
        // Keep the original expression and give every key its wire spelling.
        let name = name.unraw();
        check_name(&name)?;
        Ok(Self { name, value })
    }
}

impl Value {
    pub(crate) fn project(
        &self,
        facade: &TokenStream,
        context: &impl ToTokens,
        projection: Projection,
    ) -> TokenStream {
        let expr = &self.expr;
        let request = self.request.tokens(facade);
        let span = expr.span();
        let function = match projection {
            Projection::Text => quote_spanned!(span=> text),
            Projection::Number => quote_spanned!(span=> number),
            Projection::Field => quote_spanned!(span=> field),
        };
        quote_spanned!(span=> #facade::__private::#function::<_, #request>(#context, &(#expr)))
    }
}
