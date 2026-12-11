//! Extract PDF tool results only for a target without native document input (#227).

use verona_content::block::{ContentBlock, MediaSource};
use verona_provider::{
    adapter::{Change, Transformation},
    request::CanonicalRequest,
};

pub(super) fn text_results(request: &mut CanonicalRequest) -> Vec<Transformation> {
    let mut changes = Vec::new();
    for item in &mut request.items {
        for (block, content) in item.item.content.iter_mut().enumerate() {
            let ContentBlock::ToolResult(result) = content else {
                continue;
            };
            for (part, output) in result.content.iter_mut().enumerate() {
                let ContentBlock::Document(document) = output else {
                    continue;
                };
                let MediaSource::Base64 { media_type, data } = &document.source else {
                    continue;
                };
                if media_type != "application/pdf" {
                    continue;
                }
                let text = verona_tools_fs::documents::extract_pdf_text(data)
                    .unwrap_or_else(|err| format!("[PDF text extraction unavailable: {err}]"));
                *output = ContentBlock::text(text);
                changes.push(Transformation{
                    source:item.source.clone(),block:Some(block),
                    change:Change::Converted{reason:format!("Rendered PDF tool result part {part} as text for a model without document input")}
                });
            }
        }
    }
    changes
}
