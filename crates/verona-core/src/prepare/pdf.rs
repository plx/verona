//! Fit retained tool media to the target model without changing its canonical receipt (#227, #1018).

use verona_content::block::{ContentBlock, MediaSource};
use verona_provider::{
    adapter::{Capabilities, Change, MediaLimits, Transformation},
    request::CanonicalRequest,
};
use verona_tools_fs::documents::{extract_pdf_text, pdf_page_count};
use verona_types::MediaType;

#[derive(Default)]
struct Cost {
    images: usize,
    pages: usize,
    bytes: usize,
}

impl Cost {
    fn of(block: &ContentBlock) -> Self {
        let (source, images) = match block {
            ContentBlock::Image(image) => (&image.source, 1),
            ContentBlock::Document(document) => (&document.source, 0),
            ContentBlock::Opaque(block) if block.raw["type"] == "image" => {
                return Self {
                    images: 1,
                    ..Self::default()
                };
            }
            _ => return Self::default(),
        };
        let (bytes, pages) = match source {
            MediaSource::Base64 { media_type, data } => {
                let pages = if images == 0 && is_pdf(media_type) {
                    // The adapter handles invalid source attachments. Unreadable
                    // tool PDFs cannot displace a valid native page window.
                    pdf_page_count(data).unwrap_or(usize::MAX)
                } else {
                    0
                };
                (data.len(), pages)
            }
            MediaSource::Text { text, .. } => (text.len(), 0),
            MediaSource::Url { .. } | MediaSource::File { .. } => (0, 0),
        };
        Self {
            images,
            pages,
            bytes,
        }
    }

    fn fits(&self, remaining: &MediaLimits) -> bool {
        self.images <= remaining.images
            && self.pages <= remaining.pdf_pages
            && self.bytes <= remaining.inline_bytes
    }

    fn reserve(&self, remaining: &mut MediaLimits) {
        remaining.images = remaining.images.saturating_sub(self.images);
        remaining.pdf_pages = remaining.pdf_pages.saturating_sub(self.pages);
        remaining.inline_bytes = remaining.inline_bytes.saturating_sub(self.bytes);
    }
}

/// Whether `media_type` names a PDF, ignoring case and parameters. An
/// unrecognized media type names none.
fn is_pdf(media_type: &MediaType) -> bool {
    media_type.is(&MediaType::APPLICATION_PDF)
}

fn adaptable(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Image(_) => true,
        ContentBlock::Document(d) => {
            matches!(&d.source, MediaSource::Base64 { media_type, .. } if is_pdf(media_type))
        }
        _ => false,
    }
}

fn replacement(
    block: &ContentBlock,
    capabilities: &Capabilities,
    remaining: &mut Option<MediaLimits>,
) -> Option<(String, &'static str)> {
    if !adaptable(block) {
        return None;
    }
    if matches!(block, ContentBlock::Image(_)) && !capabilities.images {
        return Some((
            "[Tool image omitted because this model does not support image input]".into(),
            "Replaced tool image for a model without image input",
        ));
    }
    let no_pdf = matches!(block, ContentBlock::Document(_)) && !capabilities.documents;
    if !no_pdf {
        let limit = remaining.as_mut()?;
        let cost = Cost::of(block);
        if cost.fits(limit) {
            cost.reserve(limit);
            return None;
        }
    }
    match block {
        ContentBlock::Document(document) => {
            let MediaSource::Base64 { data, .. } = &document.source else {
                return None;
            };
            let text = extract_pdf_text(data)
                .unwrap_or_else(|e| format!("[PDF text extraction unavailable: {e}]"));
            let reason = if no_pdf {
                "Rendered PDF tool result as text for a model without document input"
            } else {
                "Rendered PDF tool result as text to fit request-wide media limits"
            };
            Some((text, reason))
        }
        ContentBlock::Image(_) => Some((
            "[Earlier tool image omitted to fit the request's media limit]".into(),
            "Replaced tool image to fit request-wide media limits",
        )),
        _ => None,
    }
}

pub(super) fn fit_tool_media(
    request: &mut CanonicalRequest,
    capabilities: &Capabilities,
) -> Vec<Transformation> {
    let mut remaining = capabilities.media_limits;
    if let Some(limit) = &mut remaining {
        // Preserve user attachments and all media the tool renderer cannot adapt.
        for block in request.items.iter().flat_map(|item| &item.item.content) {
            if let ContentBlock::ToolResult(result) = block {
                for part in result.content.iter().filter(|p| !adaptable(p)) {
                    Cost::of(part).reserve(limit);
                }
            } else {
                Cost::of(block).reserve(limit);
            }
        }
    }
    let mut changes = Vec::new();
    for (item_index, item) in request.items.iter_mut().enumerate().rev() {
        for (block, content) in item.item.content.iter_mut().enumerate().rev() {
            let ContentBlock::ToolResult(result) = content else {
                continue;
            };
            for (part, output) in result.content.iter_mut().enumerate() {
                if let Some((text, reason)) = replacement(output, capabilities, &mut remaining) {
                    *output = ContentBlock::text(text);
                    changes.push((
                        (item_index, block, part),
                        Transformation {
                            source: item.source.clone(),
                            block: Some(block),
                            change: Change::Converted {
                                reason: format!("{reason} (part {part})"),
                            },
                        },
                    ));
                }
            }
        }
    }
    changes.sort_unstable_by_key(|(position, _)| *position);
    changes.into_iter().map(|(_, change)| change).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_content::{
        block::{ImageBlock, ToolResultBlock},
        item::Item,
    };
    use verona_provider::request::RequestItem;

    fn image() -> ContentBlock {
        ContentBlock::Image(ImageBlock {
            source: MediaSource::Url {
                url: "https://example.invalid/figure.png".into(),
            },
        })
    }

    #[test]
    fn image_support_is_checked_before_reserving_media_budget() {
        let image = ContentBlock::Image(ImageBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::IMAGE_PNG,
                data: "iVBORw0KGgo=".into(),
            },
        });
        let generous = MediaLimits {
            images: 10,
            pdf_pages: 10,
            inline_bytes: 1024,
        };
        let tight = MediaLimits {
            images: 0,
            ..generous
        };
        for media_limits in [None, Some(generous), Some(tight)] {
            let capabilities = Capabilities {
                media_limits,
                ..Capabilities::default()
            };
            let mut remaining = media_limits;
            let (text, reason) = replacement(&image, &capabilities, &mut remaining).unwrap();
            assert!(text.contains("does not support image input"));
            assert!(reason.contains("without image input"));
            assert_eq!(remaining, media_limits);
        }

        let capable = Capabilities {
            images: true,
            ..Capabilities::default()
        };
        assert_eq!(replacement(&image, &capable, &mut None), None);
        let (text, reason) = replacement(&image, &capable, &mut Some(tight)).unwrap();
        assert!(text.contains("media limit"));
        assert!(reason.contains("media limits"));
    }

    proptest! {
        #[test]
        fn user_images_keep_priority_and_the_newest_tool_receipts_fit(
            limit in 0usize..22, pinned in 0usize..8, counts in proptest::collection::vec(0usize..7,0..12)
        ) {
            let mut request = CanonicalRequest::new("model");
            for (n,count) in counts.iter().copied().enumerate() {
                let result = ToolResultBlock::new(n.to_string(),vec![image();count]);
                request.items.push(RequestItem::new(format!("read-{n}"),Item::user(vec![result.into()])));
            }
            request.items.push(RequestItem::new("attachment",Item::user(vec![image();pinned])));
            let caps = Capabilities {
                images:true, documents:true,
                media_limits:Some(MediaLimits{images:limit,pdf_pages:100,inline_bytes:usize::MAX}),
                ..Capabilities::default()
            };
            let changes=fit_tool_media(&mut request,&caps);
            let mut remaining=limit.saturating_sub(pinned);
            let mut omitted=0;
            for (item,&count) in request.items.iter().zip(&counts).rev() {
                let ContentBlock::ToolResult(result) = &item.item.content[0] else { panic!("tool result") };
                let kept=result.content.iter().filter(|p| matches!(p,ContentBlock::Image(_))).count();
                prop_assert_eq!(kept,count.min(remaining));
                remaining-=kept;
                omitted+=count-kept;
            }
            prop_assert_eq!(omitted,changes.len());
            prop_assert_eq!(&request.items.last().unwrap().item.content,&vec![image();pinned]);
        }
    }
}
