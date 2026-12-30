//! Parse one declaration or field across all of its loggable attributes (#1060).

use proc_macro2::Span;
use syn::{
    Attribute, Error, Field, Fields, Ident, MacroDelimiter, Meta, Result, Token,
    parse::ParseStream, spanned::Spanned,
};

use crate::binding::{Modifier, Request, Strategy, reason};

enum Mode {
    Transparent,
    Structural,
}

#[derive(Default)]
struct Options {
    mode: Option<(Mode, Span)>,
    request: Request,
    correlate: Option<Span>,
    skip: bool,
}

fn loggable(attrs: &[Attribute]) -> impl Iterator<Item = &Attribute> {
    attrs.iter().filter(|attr| attr.path().is_ident("loggable"))
}

pub(super) fn forbid(attrs: &[Attribute], message: &str) -> Result<()> {
    if let Some(attr) = loggable(attrs).next() {
        return Err(Error::new(attr.span(), message));
    }
    Ok(())
}

impl Options {
    fn parse(attrs: &[Attribute], on_type: bool) -> Result<Self> {
        let mut options = Self::default();
        for attr in loggable(attrs) {
            if !matches!(&attr.meta, Meta::List(list) if matches!(list.delimiter, MacroDelimiter::Paren(_)))
            {
                return Err(Error::new(
                    attr.span(),
                    "use #[loggable(...)] with one or more options",
                ));
            }
            attr.parse_args_with(|input: ParseStream<'_>| {
                if input.is_empty() {
                    return Err(input.error("supply at least one loggable option"));
                }
                while !input.is_empty() {
                    options.option(input, on_type)?;
                    if !input.is_empty() {
                        input.parse::<Token![,]>()?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(options)
    }

    fn option(&mut self, input: ParseStream<'_>, on_type: bool) -> Result<()> {
        let key: Ident = input.parse()?;
        let span = key.span();
        let request = &mut self.request;
        if self.skip
            || (key == "skip"
                && (request.modifier.is_some() || request.strategy.is_some() || request.reason))
        {
            return Err(Error::new(span, "skip must appear alone"));
        }
        if key == "skip" {
            if on_type {
                return Err(Error::new(span, "skip is only for fields"));
            }
            self.skip = true;
        } else if key == "structural" || key == "transparent" {
            if !on_type {
                return Err(Error::new(span, "choose the logging mode only on the type"));
            }
            if self.mode.is_some() {
                return Err(Error::new(
                    span,
                    "choose one mode, structural or transparent",
                ));
            }
            let mode = if key == "transparent" {
                Mode::Transparent
            } else {
                Mode::Structural
            };
            self.mode = Some((mode, span));
        } else if key == "reason" {
            if request.reason {
                return Err(Error::new(span, "supply one reason"));
            }
            input.parse::<Token![=]>()?;
            reason(input)?;
            request.reason = true;
        } else if let Some(
            modifier @ (Modifier::Public | Modifier::Private | Modifier::Sensitive),
        ) = Modifier::parse(&key)
        {
            if request.modifier.replace(modifier).is_some() {
                return Err(Error::new(span, "choose one visibility"));
            }
        } else if let Some(strategy) = Strategy::parse(&key) {
            if request.strategy.replace(strategy).is_some() {
                return Err(Error::new(span, "choose one strategy"));
            }
            if matches!(strategy, Strategy::Correlate) {
                self.correlate = Some(span);
            }
        } else {
            return Err(Error::new(
                span,
                format!("unsupported loggable option `{key}`"),
            ));
        }
        Ok(())
    }
}

pub(super) fn field(field: &Field) -> Result<Option<Request>> {
    let options = Options::parse(&field.attrs, false)?;
    Ok((!options.skip).then_some(options.request))
}

pub(super) fn declaration<'a>(
    attrs: &[Attribute],
    fields: Option<&'a Fields>,
) -> Result<(Request, Option<&'a Field>)> {
    let options = Options::parse(attrs, true)?;
    let single = fields
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.iter().next());
    let inner = match options.mode {
        Some((Mode::Transparent, span)) => Some(
            single.ok_or_else(|| Error::new(span, "transparent requires a one-field struct"))?,
        ),
        None if matches!(fields, Some(Fields::Unnamed(_))) => single,
        Some((Mode::Structural, _)) | None => None,
    };
    if let Some(inner) = inner {
        forbid(&inner.attrs, "put transparent overrides on the type")?;
    } else if let Some(span) = options.correlate {
        return Err(Error::new(
            span,
            "cannot correlate a structure, implement an explicit identity instead",
        ));
    }
    Ok((options.request, inner))
}
