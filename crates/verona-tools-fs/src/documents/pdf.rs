//! Native PDF page windows and bounded fallback text extraction (#227).

use std::collections::BTreeSet;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use lopdf::{Document, LoadOptions, ObjectId};
use verona_tools::result::{ToolContent, ToolError};
use verona_types::{ByteSize, MediaType, error::ErrorChain};

use super::{MAX_INPUT_BYTES, View, selected};

mod slice;

const MAX_PAGES: usize = 4096;
const PAGE_LIMIT: usize = 100;
const MAX_DECODED_STREAM_BYTES: usize = 16 * 1024 * 1024;
/// The most bytes of text [`extract_pdf_text`] returns.
const MAX_TEXT_BYTES: usize = 100 * 1024;

/// The error for a step that `lopdf` could not do. Its message often says only
/// which step failed, and one of its causes says why.
fn failed(what: &str, error: &lopdf::Error) -> ToolError {
    ToolError::failed(format!("{what}: {}", ErrorChain::new(error)))
}

/// The error for a PDF over [`MAX_INPUT_BYTES`].
fn too_large() -> ToolError {
    ToolError::failed(format!(
        "PDF exceeds the {} input limit",
        ByteSize::from_len(MAX_INPUT_BYTES)
    ))
}

fn load(bytes: &[u8]) -> Result<(Document, Vec<ObjectId>), ToolError> {
    let doc = Document::load_mem_with_options(
        bytes,
        LoadOptions::with_max_decompressed_size(MAX_DECODED_STREAM_BYTES),
    )
    .map_err(|e| failed("Cannot read PDF", &e))?;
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
                .map_err(|e| failed("Invalid PDF page", &e))?;
            let Ok(parent) = dict.get(b"Parent") else {
                break;
            };
            current = parent
                .as_reference()
                .map_err(|e| failed("Invalid PDF parent", &e))?;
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
        media_type: MediaType::APPLICATION_PDF,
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
    let info =
        Document::load_metadata_mem(&bytes).map_err(|e| failed("Invalid PDF metadata", &e))?;
    if info.encrypted || info.page_count == 0 {
        return Err(ToolError::failed(
            "PDF must be unencrypted and contain at least one page",
        ));
    }
    Ok(info.page_count as usize)
}

#[expect(
    clippy::map_err_ignore,
    reason = "the error adds only the place of the bad character, which does not help the model"
)]
fn inline_bytes(data: &str) -> Result<Vec<u8>, ToolError> {
    if data.len() > MAX_INPUT_BYTES.div_ceil(3) * 4 {
        return Err(too_large());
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
    let mut text = String::new();
    pdf_text_matches(&bytes, |part| {
        let remaining = MAX_TEXT_BYTES - text.len();
        if part.len() > remaining {
            text.push_str(&part[..part.floor_char_boundary(remaining)]);
            text.push_str("\n[PDF text truncated at the output limit]");
            return true;
        }
        text.push_str(part);
        false
    })?;
    if text.trim().is_empty() {
        text.push_str("[PDF has no extractable text]");
    }
    Ok(text)
}

/// Tests the extracted text of each page in a native document window, stopping on a match.
/// Scans past the display limit used by [`extract_pdf_text`] while retaining the same
/// per-page decompression and document-size bounds.
///
/// # Errors
/// Returns an error for an unreadable PDF or one outside the document read limits.
pub fn pdf_text_matches(
    bytes: &[u8],
    mut matches: impl FnMut(&str) -> bool,
) -> Result<bool, ToolError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(too_large());
    }
    let (doc, pages) = load(bytes)?;
    if pages.len() > PAGE_LIMIT {
        return Err(ToolError::failed("PDF text window exceeds 100 pages"));
    }
    for (page, _) in (1..).zip(&pages) {
        let part = doc
            .extract_text_with_limit(&[page], MAX_DECODED_STREAM_BYTES)
            .map_err(|e| failed(&format!("Cannot extract PDF page {page}"), &e))?;
        if matches(&part) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_text_on_a_later_page_is_scanned_after_the_display_limit() {
        let fixture = include_bytes!("../../tests/fixtures/three-pages.pdf");
        let (mut doc, pages) = load(fixture).unwrap();
        let large = format!("BT /F1 12 Tf ({} ) Tj ET", "x".repeat(MAX_TEXT_BYTES + 1));
        doc.change_page_content(pages[0], large.into_bytes())
            .unwrap();
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let displayed = extract_pdf_text(&BASE64_STANDARD.encode(&bytes)).unwrap();
        assert!(displayed.contains("PDF text truncated"));
        assert!(!displayed.contains("second page text"));
        assert!(pdf_text_matches(&bytes, |text| text.contains("second page text")).unwrap());
    }

    #[test]
    fn an_unreadable_pdf_says_why() {
        const WHY: &str = "couldn't parse input: invalid file header";
        let error = pdf_text_matches(b"not a PDF", |_| false).unwrap_err();
        assert_eq!(error.to_string(), format!("Cannot read PDF: {WHY}"));
        let error = pdf_page_count(&BASE64_STANDARD.encode("not a PDF")).unwrap_err();
        assert_eq!(error.to_string(), format!("Invalid PDF metadata: {WHY}"));
    }

    #[test]
    fn an_oversized_pdf_names_the_input_limit() {
        let error = pdf_text_matches(&vec![0; MAX_INPUT_BYTES + 1], |_| false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("PDF exceeds the 32 MiB input limit"),
            "{error}"
        );
    }
}
