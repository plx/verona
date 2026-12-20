//! Decode one literal and account for every character in its slots (#1059).

use proc_macro2::{Span, TokenTree};
use syn::{
    Error, Ident, LitStr, Result,
    ext::IdentExt,
    parse::{ParseStream, Parser},
};

/// Accept only a literal token, including raw strings. Parsing an expression
/// first would also accept grouped literals and allow nested macro expansion.
pub(crate) fn literal(input: ParseStream<'_>, what: &str) -> Result<LitStr> {
    let span = input.span();
    if let Ok(TokenTree::Literal(lit)) = input.parse()
        && let Ok(text) = syn::parse2::<LitStr>(TokenTree::Literal(lit).into())
        && text.suffix().is_empty()
    {
        return Ok(text);
    }
    Err(Error::new(
        span,
        format!("use one string literal for the {what}"),
    ))
}

pub(crate) enum Piece {
    Text(String),
    Slot {
        name: String,
        directive: Option<Directive>,
    },
}

pub(crate) struct Directive {
    pub(crate) kind: Kind,
    pub(crate) format: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Numeric,
    Integer,
    Float,
}

/// Only the validated number directive goes into a generated format literal.
/// Neither the template nor a caller-provided name goes to Rust's formatter.
fn kind(spec: &str) -> std::result::Result<Kind, &'static str> {
    let unsupported = "unsupported format, use a width, integer base or fractional precision";
    let (prefix, rest) = match spec.strip_prefix('#') {
        Some(rest) => (true, rest),
        None => (false, spec),
    };
    let (family, width) = if let Some(width) = rest.strip_suffix(['b', 'o', 'x', 'X']) {
        (Kind::Integer, width)
    } else if prefix {
        return Err(unsupported);
    } else if let Some((width, precision)) = rest.split_once('.') {
        if !precision.bytes().all(|b| b.is_ascii_digit())
            || !matches!(precision.parse::<u8>(), Ok(0..=16))
        {
            return Err("use a literal precision from 0 to 16");
        }
        (Kind::Float, width)
    } else if rest.is_empty() {
        return Err(unsupported);
    } else {
        (Kind::Numeric, rest)
    };
    if !width.is_empty() {
        if width.contains(['$', '*']) {
            return Err("use a literal width from 1 to 64");
        }
        if !width.bytes().all(|b| b.is_ascii_digit()) {
            return Err(unsupported);
        }
        let digits = width.strip_prefix('0').unwrap_or(width);
        if !matches!(digits.parse::<u8>(), Ok(1..=64)) {
            return Err("use a literal width from 1 to 64");
        }
    }
    Ok(family)
}

fn slot(body: &str, span: Span) -> Result<Piece> {
    let (name, spec) = body
        .split_once(':')
        .map_or((body, None), |(n, s)| (n, Some(s)));
    // Rust raw identifiers bind under the unescaped name, e.g. r#type
    // corresponds to {type}. Reject trivia, paths and partial identifiers.
    if name == "_"
        || name.starts_with("r#")
        || name
            .chars()
            .any(|c| c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_')
        || !Ident::parse_any.parse_str(name).is_ok_and(|id| id == name)
    {
        return Err(Error::new(
            span,
            "use a named slot such as `{count}` and bind it explicitly",
        ));
    }
    let directive = spec
        .map(|spec| {
            let kind =
                kind(spec).map_err(|why| Error::new(span, format!("slot `{name}`. {why}")))?;
            Ok::<_, Error>(Directive {
                kind,
                format: format!("{{:{spec}}}"),
            })
        })
        .transpose()?;
    Ok(Piece::Slot {
        name: name.into(),
        directive,
    })
}

pub(crate) fn parse(template: &LitStr) -> Result<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let decoded = template.value();
    let mut rest = decoded.as_str();
    while let Some(next) = rest.find(['{', '}']) {
        let (prefix, braces) = rest.split_at(next);
        text.push_str(prefix);
        if let Some(tail) = braces.strip_prefix("{{") {
            text.push('{');
            rest = tail;
        } else if let Some(tail) = braces.strip_prefix("}}") {
            text.push('}');
            rest = tail;
        } else if let Some(body) = braces.strip_prefix('{')
            && let Some((body, tail)) = body.split_once('}')
            && !body.contains('{')
        {
            if !text.is_empty() {
                pieces.push(Piece::Text(std::mem::take(&mut text)));
            }
            pieces.push(slot(body, template.span())?);
            rest = tail;
        } else {
            return Err(Error::new(
                template.span(),
                "unmatched brace, double literal braces as `{{` or `}}`",
            ));
        }
    }
    text.push_str(rest);
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::{Kind, kind};

    #[test]
    fn counts_and_modifiers_form_a_closed_grammar() {
        for width in 0..=70 {
            for padding in ["", "0"] {
                let digits = format!("{padding}{width}");
                assert_eq!(
                    kind(&digits).ok(),
                    (1..=64).contains(&width).then_some(Kind::Numeric)
                );
                for prefix in ["", "#"] {
                    for base in ['b', 'o', 'x', 'X'] {
                        assert_eq!(
                            kind(&format!("{prefix}{digits}{base}")).ok(),
                            (1..=64).contains(&width).then_some(Kind::Integer)
                        );
                    }
                }
                for precision in 0..20 {
                    assert_eq!(
                        kind(&format!("{digits}.{precision}")).ok(),
                        ((1..=64).contains(&width) && precision <= 16).then_some(Kind::Float)
                    );
                }
            }
        }
        for spec in [
            "",
            "#",
            "+2",
            "#1",
            "#.1",
            ".+1",
            "x?",
            "2.x",
            "*",
            "2$",
            "0x",
            ".",
            "0.2",
            "1..2",
            "1.1x",
            "1.2$",
            "1.2e",
            "1>4",
            "08x ",
            "９",
            "4294967296",
            ".4294967296",
            "03.1\0",
        ] {
            assert!(kind(spec).is_err(), "unexpected directive {spec:?}");
        }
    }
}
