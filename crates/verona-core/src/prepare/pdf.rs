//! Fit retained tool media without changing the receipt (#227, #1018, #1047).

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
    fn of(block: &ContentBlock, media: Option<Media<'_>>) -> Self {
        let source = match block {
            ContentBlock::Image(image) => &image.source,
            ContentBlock::Document(document) => &document.source,
            ContentBlock::Opaque(block) if block.raw["type"] == "image" => {
                return Self {
                    images: 1,
                    ..Self::default()
                };
            }
            _ => return Self::default(),
        };
        let bytes = match source {
            MediaSource::Base64 { data, .. } => data.len(),
            MediaSource::Text { text, .. } => text.len(),
            MediaSource::Url { .. } | MediaSource::File { .. } => 0,
        };
        let pages = match media {
            // Unreadable tool PDFs cannot displace a valid native page window.
            Some(Media::Pdf(data)) => pdf_page_count(data).unwrap_or(usize::MAX),
            _ => 0,
        };
        Self {
            images: usize::from(matches!(media, Some(Media::Image))),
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

#[derive(Clone, Copy)]
enum Media<'a> {
    Image,
    Pdf(&'a str),
}

// A tool can return a named image as a document. Some adapters check its
// MIME type and others explicitly accept it as a file regardless of type.
fn adaptable(block: &ContentBlock, by_type: bool) -> Option<Media<'_>> {
    let source = match block {
        ContentBlock::Image(image) if by_type => &image.source,
        ContentBlock::Image(_) => return Some(Media::Image),
        ContentBlock::Document(document) => &document.source,
        _ => return None,
    };
    if let MediaSource::Base64 { media_type, data } = source {
        if media_type.is(&MediaType::APPLICATION_PDF) {
            return Some(Media::Pdf(data));
        }
        if by_type && media_type.is_image() {
            return Some(Media::Image);
        }
    }
    matches!(block, ContentBlock::Image(_)).then_some(Media::Image)
}

fn replacement(
    block: &ContentBlock,
    capabilities: &Capabilities,
    by_type: bool,
    remaining: &mut Option<MediaLimits>,
) -> Option<(String, &'static str)> {
    let media = adaptable(block, by_type)?;
    if !capabilities.images
        && (matches!(media, Media::Image) || matches!(block, ContentBlock::Image(_)))
    {
        return Some((
            "[Tool image omitted because this model does not support image input]".into(),
            "Replaced tool image for a model without image input",
        ));
    }
    let no_pdf = matches!(media, Media::Pdf(_)) && !capabilities.documents;
    if !no_pdf {
        let limit = remaining.as_mut()?;
        let cost = Cost::of(block, Some(media));
        if cost.fits(limit) {
            cost.reserve(limit);
            return None;
        }
    }
    match media {
        Media::Pdf(data) => {
            let text = extract_pdf_text(data)
                .unwrap_or_else(|e| format!("[PDF text extraction unavailable: {e}]"));
            let reason = if no_pdf {
                "Rendered PDF tool result as text for a model without document input"
            } else {
                "Rendered PDF tool result as text to fit request-wide media limits"
            };
            Some((text, reason))
        }
        Media::Image => Some((
            "[Earlier tool image omitted to fit the request's media limit]".into(),
            "Replaced tool image to fit request-wide media limits",
        )),
    }
}

pub(super) fn fit_tool_media(
    request: &mut CanonicalRequest,
    capabilities: &Capabilities,
    by_type: bool,
) -> Vec<Transformation> {
    let mut remaining = capabilities.media_limits;
    if let Some(limit) = &mut remaining {
        // Preserve user attachments and all media the tool renderer cannot adapt.
        for block in request.items.iter().flat_map(|item| &item.item.content) {
            if let ContentBlock::ToolResult(result) = block {
                for part in result
                    .content
                    .iter()
                    .filter(|p| adaptable(p, by_type).is_none())
                {
                    Cost::of(part, None).reserve(limit);
                }
            } else {
                Cost::of(block, adaptable(block, by_type)).reserve(limit);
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
                if let Some((text, reason)) =
                    replacement(output, capabilities, by_type, &mut remaining)
                {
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
        block::{DocumentBlock, ImageBlock, ToolResultBlock},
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
            let (text, reason) = replacement(&image, &capabilities, false, &mut remaining).unwrap();
            assert!(text.contains("does not support image input"));
            assert!(reason.contains("without image input"));
            assert_eq!(remaining, media_limits);
        }

        let capable = Capabilities {
            images: true,
            ..Capabilities::default()
        };
        assert_eq!(replacement(&image, &capable, false, &mut None), None);
        let (text, reason) = replacement(&image, &capable, false, &mut Some(tight)).unwrap();
        assert!(text.contains("media limit"));
        assert!(reason.contains("media limits"));
    }

    #[test]
    fn only_adapters_that_check_inline_types_count_an_image_file_as_an_image() {
        let file = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::new("Image/PNG; name=chart.png").unwrap(),
                data: "iVBORw0KGgo=".into(),
            },
            title: Some("chart.png".into()),
            context: None,
            enable_citations: false,
        });
        let limits = MediaLimits {
            images: 1,
            pdf_pages: 4,
            inline_bytes: 128,
        };
        let mut remaining = Some(limits);
        let mut caps = Capabilities {
            documents: true,
            ..Capabilities::default()
        };
        assert_eq!(replacement(&file, &caps, false, &mut remaining), None);
        let (_, reason) = replacement(&file, &caps, true, &mut remaining).unwrap();
        assert!(reason.contains("without image input"));
        assert_eq!(remaining, Some(limits));

        caps.images = true;
        assert_eq!(replacement(&file, &caps, true, &mut remaining), None);
        assert_eq!(
            remaining,
            Some(MediaLimits {
                images: 0,
                inline_bytes: 116,
                ..limits
            })
        );
        let (_, reason) = replacement(&file, &caps, true, &mut remaining).unwrap();
        assert!(reason.contains("media limits"));
    }

    #[test]
    fn an_inline_pdf_in_an_image_block_checks_document_support_too() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        let pdf = ContentBlock::Image(ImageBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::APPLICATION_PDF,
                data: BASE64_STANDARD.encode(include_bytes!(
                    "../../../verona-tools-fs/tests/fixtures/three-pages.pdf"
                )),
            },
        });
        let caps = Capabilities {
            images: true,
            ..Capabilities::default()
        };
        assert_eq!(replacement(&pdf, &caps, false, &mut None), None);
        let (text, reason) = replacement(&pdf, &caps, true, &mut None).unwrap();
        assert!(!text.is_empty() && !text.contains("extraction unavailable"));
        assert!(reason.contains("without document input"));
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
            let changes=fit_tool_media(&mut request,&caps,false);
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
