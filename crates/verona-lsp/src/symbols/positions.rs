//! Resolve a symbol to a UTF-16 span without asking the model for coordinates (#213).

use lsp_types::{
    DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse, Position, Range, SymbolKind,
    TextDocumentIdentifier, Uri, request::DocumentSymbolRequest,
};
use serde_json::{Value, json};
use verona_tools::result::ToolError;

use super::{Arguments, unavailable};
use crate::client::Client;

pub(super) struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub range: Range,
    pub selection: bool,
}

pub(super) fn span(range: Range) -> Value {
    let position = |p: Position| {
        json!({
            "line":u64::from(p.line)+1,
            "column":u64::from(p.character)+1
        })
    };
    json!({"start":position(range.start),"end":position(range.end)})
}

pub(super) async fn outline(client: &Client, uri: &Uri) -> Result<Vec<Symbol>, ToolError> {
    let params = DocumentSymbolParams {
        text_document: TextDocumentIdentifier::new(uri.clone()),
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        partial_result_params: lsp_types::PartialResultParams::default(),
    };
    let response = client
        .request::<DocumentSymbolRequest>(params)
        .await
        .map_err(|_| unavailable())?;
    let mut result = Vec::new();
    match response {
        Some(DocumentSymbolResponse::Nested(symbols)) => flatten(symbols, &mut result),
        Some(DocumentSymbolResponse::Flat(symbols)) => {
            result.extend(
                symbols
                    .into_iter()
                    .filter(|s| s.location.uri == *uri)
                    .map(|s| Symbol {
                        name: s.name,
                        kind: s.kind,
                        range: s.location.range,
                        selection: false,
                    }),
            );
        }
        None => {}
    }
    Ok(result)
}

fn flatten(symbols: Vec<DocumentSymbol>, result: &mut Vec<Symbol>) {
    for symbol in symbols {
        result.push(Symbol {
            name: symbol.name,
            kind: symbol.kind,
            range: symbol.selection_range,
            selection: true,
        });
        if let Some(children) = symbol.children {
            flatten(children, result);
        }
    }
}

pub(super) async fn resolve(
    client: &Client,
    args: &Arguments,
    uri: &Uri,
    text: &str,
) -> Result<Range, ToolError> {
    let name = args
        .symbol
        .as_deref()
        .ok_or_else(|| ToolError::invalid_arguments("This operation needs a symbol."))?;
    if args.occurrence.is_none()
        && matches!(
            client.capabilities().document_symbol_provider,
            Some(lsp_types::OneOf::Left(true) | lsp_types::OneOf::Right(_))
        )
    {
        let entries = outline(client, uri).await?;
        let mut named = entries.iter().filter(|s| s.name == name);
        if let Some(first) = named.next() {
            if named.next().is_some() {
                return Err(ambiguous());
            }
            // Flat SymbolInformation can point at the entire declaration,
            // including keywords before the name. Hierarchical responses
            // include an explicit selection range for the identifier.
            return if first.selection {
                Ok(first.range)
            } else {
                find(text, name, Some(1), Some(first.range))
            };
        }
    }
    find(
        text,
        name,
        args.occurrence.map(std::num::NonZeroUsize::get),
        None,
    )
}

fn ambiguous() -> ToolError {
    ToolError::invalid_arguments("Ambiguous symbol. Set occurrence to a one-based textual match.")
}

fn find(
    text: &str,
    name: &str,
    occurrence: Option<usize>,
    inside: Option<Range>,
) -> Result<Range, ToolError> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let width = u32::try_from(name.encode_utf16().count())
        .map_err(|_| ToolError::invalid_arguments("The symbol name is too long."))?;
    let mut found = None;
    let mut seen = 0;
    let mut previous = 0;
    let mut position = Position::default();
    for (index, _) in text.match_indices(name) {
        if text[..index].chars().next_back().is_some_and(word)
            || text[index + name.len()..].chars().next().is_some_and(word)
        {
            continue;
        }
        advance(&mut position, &text[previous..index]);
        previous = index;
        let end = Position::new(position.line, position.character + width);
        if inside.is_some_and(|r| position < r.start || end > r.end) {
            continue;
        }
        seen += 1;
        let range = Range::new(position, end);
        if occurrence == Some(seen) {
            return Ok(range);
        }
        if occurrence.is_none() && found.replace(range).is_some() {
            return Err(ambiguous());
        }
    }
    found.ok_or_else(|| {
        ToolError::invalid_arguments("No such symbol or occurrence in the source file.")
    })
}

fn advance(position: &mut Position, text: &str) {
    let mut cr = false;
    for c in text.chars() {
        match c {
            '\n' if cr => {}
            '\r' | '\n' => {
                position.line += 1;
                position.character = 0;
            }
            // A character outside the Basic Multilingual Plane takes two
            // UTF-16 code units.
            _ => position.character += if u32::from(c) > 0xFFFF { 2 } else { 1 },
        }
        cr = c == '\r';
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occurrence_counts_whole_names_and_handles_mixed_endings() {
        let text = "itemized\r\nitem + item_1\r🎯 item";
        assert!(find(text, "item", None, None).is_err());
        assert_eq!(
            find(text, "item", Some(2), None).unwrap().start,
            Position::new(2, 3)
        );
        assert!(find(text, "item", Some(3), None).is_err());
    }

    #[test]
    fn a_flat_outline_can_cover_the_entire_declaration() {
        let area = Range::new(Position::new(1, 0), Position::new(1, 22));
        let text = "first()\r\nint first(void);";
        assert_eq!(
            find(text, "first", Some(1), Some(area)).unwrap().start,
            Position::new(1, 4)
        );
    }

    proptest::proptest! {
        #[test]
        fn columns_use_utf16_instead_of_bytes(prefix in "[^\r\n]{0,80}") {
            let prefix = prefix.replace("target", "xxxxxx");
            let text = format!("first\r\n{prefix} target");
            let range = find(&text,"target",Some(1),None).expect("target");
            let column = u32::try_from(prefix.encode_utf16().count()).expect("short") + 1;
            proptest::prop_assert_eq!(range.start,Position::new(1,column));
            proptest::prop_assert_eq!(range.end,Position::new(1,column+6));
        }
    }
}
