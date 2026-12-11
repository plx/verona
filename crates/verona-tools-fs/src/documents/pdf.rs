//! Native PDF page windows and bounded fallback text extraction (#227).

use std::collections::BTreeSet;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use lopdf::{Document, LoadOptions, ObjectId};
use verona_tools::result::{ToolContent, ToolError};

use super::{MAX_INPUT, View, selected};

mod slice;

const MAX_PAGES: usize = 4096;
const PAGE_LIMIT: usize = 100;
const MAX_DECODED_STREAM: usize = 16 * 1024 * 1024;
const MAX_TEXT: usize = 100 * 1024;

fn load(bytes: &[u8]) -> Result<(Document, Vec<ObjectId>), ToolError> {
    let doc = Document::load_mem_with_options(
        bytes,
        LoadOptions::with_max_decompressed_size(MAX_DECODED_STREAM),
    )
    .map_err(|e| ToolError::failed(format!("Cannot read PDF: {e}")))?;
    if doc.is_encrypted() {
        return Err(ToolError::failed("Cannot read an encrypted PDF"));
    }
    let pages: Vec<_> = doc.page_iter().take(MAX_PAGES + 1).collect();
    if pages.is_empty() || pages.len() > MAX_PAGES {
        return Err(ToolError::failed(
            "PDF page count must be between 1 and 4096",
        ));
    }
    // Page export and text extraction walk the parent chain for inherited properties.
    let mut checked = BTreeSet::new();
    for page in &pages {
        let mut current = *page;
        let mut path = BTreeSet::new();
        while !checked.contains(&current) {
            if !path.insert(current) || path.len() > 128 {
                return Err(ToolError::failed("Invalid PDF page ancestry"));
            }
            let dict = doc
                .get_dictionary(current)
                .map_err(|e| ToolError::failed(format!("Invalid PDF page: {e}")))?;
            let Ok(parent) = dict.get(b"Parent") else {
                break;
            };
            current = parent
                .as_reference()
                .map_err(|e| ToolError::failed(format!("Invalid PDF parent: {e}")))?;
        }
        checked.extend(path);
    }
    Ok((doc, pages))
}

pub(super) fn read(
    bytes: Vec<u8>,
    title: String,
    offset: usize,
    limit: usize,
) -> Result<View, ToolError> {
    let (doc, pages) = load(&bytes)?;
    let total = pages.len();
    let window = selected(total, offset, limit.min(PAGE_LIMIT))?;
    let returned = window.len();
    let bytes = if returned == total {
        bytes
    } else {
        slice::pages(&doc, &pages[window.clone()])?
    };
    let mut content = vec![ToolContent::text(format!(
        "PDF pages {}–{} of {total}.",
        offset, window.end
    ))];
    content.push(ToolContent::Document {
        media_type: "application/pdf".into(),
        data: BASE64_STANDARD.encode(bytes),
        title: if title.to_ascii_lowercase().ends_with(".pdf") {
            title
        } else {
            format!("{title}.pdf")
        },
    });
    Ok(View {
        content,
        total,
        returned,
        truncated: false,
    })
}

/// Count pages charged to the provider for a bounded inline PDF.
///
/// # Errors
/// Returns an error on oversized, malformed or encrypted PDF input.
pub fn pdf_page_count(data: &str) -> Result<usize, ToolError> {
    let bytes = inline_bytes(data)?;
    let info = Document::load_metadata_mem(&bytes)
        .map_err(|e| ToolError::failed(format!("Invalid PDF metadata: {e}")))?;
    if info.encrypted || info.page_count == 0 {
        return Err(ToolError::failed(
            "PDF must be unencrypted and contain at least one page",
        ));
    }
    Ok(info.page_count as usize)
}

fn inline_bytes(data: &str) -> Result<Vec<u8>, ToolError> {
    if data.len() > MAX_INPUT.div_ceil(3) * 4 {
        return Err(ToolError::failed("PDF exceeds the 32 MiB input limit"));
    }
    BASE64_STANDARD
        .decode(data)
        .map_err(|_| ToolError::failed("Invalid base64 PDF"))
}

/// Extract bounded readable text from an inline PDF tool result when a provider cannot accept PDFs.
/// Page selection has already been applied to the stored bytes.
///
/// # Errors
/// Returns an error for an unreadable PDF or one outside the document read limits.
pub fn extract_pdf_text(base64: &str) -> Result<String, ToolError> {
    let bytes = inline_bytes(base64)?;
    let (doc, pages) = load(&bytes)?;
    if pages.len() > PAGE_LIMIT {
        return Err(ToolError::failed("PDF text window exceeds 100 pages"));
    }
    let mut text = String::new();
    let count =
        u32::try_from(pages.len()).map_err(|_| ToolError::failed("PDF contains too many pages"))?;
    for page in 1..=count {
        let part = doc
            .extract_text_with_limit(&[page], MAX_DECODED_STREAM)
            .map_err(|e| ToolError::failed(format!("Cannot extract PDF page {page}: {e}")))?;
        let remaining = MAX_TEXT - text.len();
        if part.len() > remaining {
            text.push_str(&part[..part.floor_char_boundary(remaining)]);
            text.push_str("\n[PDF text truncated at the output limit]");
            break;
        }
        text.push_str(&part);
    }
    if text.trim().is_empty() {
        text.push_str("[PDF has no extractable text]");
    }
    Ok(text)
}
