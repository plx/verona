//! Native image and document input, with first-party Messages request limits (#195).
//! See the [vision](https://platform.claude.com/docs/en/build-with-claude/vision),
//! [PDF](https://platform.claude.com/docs/en/build-with-claude/pdf-support) and
//! [Files API](https://platform.claude.com/docs/en/build-with-claude/files) references.

use super::{Draft, PROVIDER, Violation, base_model_id};
use crate::wire::{CitationConfig, ContentBlockParam, DocumentParam, ImageParam, MediaSourceParam};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use imagesize::{ImageSize, ImageType};
use verona_catalog::model::{Catalog, Modality};
use verona_content::block::{ContentBlock, MediaSource};
use verona_provider::request::{CanonicalRequest, RequestSourceRef};
use verona_types::BilledTokens;

pub(crate) const MAX_REQUEST_BYTES: usize = 128 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

pub(crate) struct Support {
    pub(crate) images: bool,
    pub(crate) documents: bool,
    pub(crate) count_limit: usize,
}

/// What `catalog` says `model` accepts, looked up by its id and then by its
/// [base id](base_model_id). A model the catalog does not list accepts no
/// media and gets the smaller count limit.
pub(crate) fn support(catalog: &Catalog, model: &str) -> Support {
    let model = catalog
        .get(PROVIDER, model)
        .or_else(|| catalog.get(PROVIDER, base_model_id(model)));
    Support {
        images: model.is_some_and(|m| m.modalities.accepts(&Modality::Image)),
        documents: model.is_some_and(|m| m.modalities.accepts(&Modality::Pdf)),
        count_limit: if model.is_some_and(|m| m.context_window >= BilledTokens::new(1_000_000)) {
            600
        } else {
            100
        },
    }
}

/// Reason a media input cannot be lowered. Messages never include the supplied bytes or URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    /// A source, MIME type or provider reference is unsupported.
    #[error("{0}")]
    Invalid(&'static str),
    /// A size or count exceeds a first-party Messages limit.
    #[error("{kind} is {actual}, above the limit of {limit}")]
    Limit {
        /// The measured quantity and units.
        kind: &'static str,
        /// Observed size or count.
        actual: usize,
        /// Maximum accepted size or count.
        limit: usize,
    },
}

pub(super) struct MediaInput {
    support: Support,
    inline_bytes: usize,
    pdf_pages: usize,
}

impl MediaInput {
    pub(super) fn new(request: &CanonicalRequest, catalog: &Catalog) -> Self {
        Self {
            support: support(catalog, request.model.as_str()),
            inline_bytes: 0,
            pdf_pages: 0,
        }
    }

    pub(super) fn lower(&mut self, block: &ContentBlock) -> Result<ContentBlockParam, MediaError> {
        match block {
            ContentBlock::Image(image) if self.support.images => {
                Ok(ContentBlockParam::Image(ImageParam {
                    source: self.source(&image.source, true)?,
                    cache_control: None,
                }))
            }
            ContentBlock::Document(doc) if self.support.documents => {
                Ok(ContentBlockParam::Document(DocumentParam {
                    source: self.source(&doc.source, false)?,
                    title: doc.title.clone(),
                    context: doc.context.clone(),
                    citations: doc
                        .enable_citations
                        .then_some(CitationConfig { enabled: true }),
                    cache_control: None,
                }))
            }
            _ => Err(MediaError::Invalid(
                "selected model does not advertise this media input",
            )),
        }
    }

    fn source(
        &mut self,
        source: &MediaSource,
        image: bool,
    ) -> Result<MediaSourceParam, MediaError> {
        match source {
            MediaSource::Base64 { media_type, data } => {
                if image {
                    check_limit("base64 image bytes", data.len(), MAX_IMAGE_BYTES)?;
                    if !matches!(
                        media_type.as_str(),
                        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                    ) {
                        return Err(MediaError::Invalid("unsupported image MIME type"));
                    }
                } else if media_type != "application/pdf" {
                    return Err(MediaError::Invalid(
                        "inline binary documents require application/pdf",
                    ));
                }
                self.add_inline(data.len())?;
                if !image {
                    let bytes = BASE64_STANDARD
                        .decode(data)
                        .map_err(|_| MediaError::Invalid("invalid PDF base64"))?;
                    let metadata = lopdf::Document::load_metadata_mem(&bytes)
                        .map_err(|_| MediaError::Invalid("invalid PDF metadata"))?;
                    if metadata.encrypted || metadata.page_count == 0 {
                        return Err(MediaError::Invalid(
                            "PDF must be unencrypted and contain at least one page",
                        ));
                    }
                    self.pdf_pages = self.pdf_pages.saturating_add(metadata.page_count as usize);
                    check_limit("PDF pages", self.pdf_pages, self.support.count_limit)?;
                }
                Ok(MediaSourceParam::Base64 {
                    media_type: media_type.clone(),
                    data: data.clone(),
                })
            }
            MediaSource::Text { media_type, text } if !image && media_type == "text/plain" => {
                self.add_inline(text.len())?;
                Ok(MediaSourceParam::Text {
                    media_type: media_type.clone(),
                    data: text.clone(),
                })
            }
            MediaSource::File { provider, file_id }
                if provider == PROVIDER && !file_id.trim().is_empty() =>
            {
                Ok(MediaSourceParam::File {
                    file_id: file_id.clone(),
                })
            }
            MediaSource::Url { url }
                if reqwest::Url::parse(url).is_ok_and(|u| {
                    matches!(u.scheme(), "http" | "https") && u.host().is_some()
                }) =>
            {
                Ok(MediaSourceParam::Url { url: url.clone() })
            }
            _ => Err(MediaError::Invalid(
                "unsupported media source or invalid provider file reference",
            )),
        }
    }

    fn add_inline(&mut self, bytes: usize) -> Result<(), MediaError> {
        self.inline_bytes = self.inline_bytes.saturating_add(bytes);
        check_limit(
            "combined inline media bytes",
            self.inline_bytes,
            MAX_REQUEST_BYTES,
        )
    }

    pub(super) fn check(
        &self,
        drafts: &[Draft],
        request: &CanonicalRequest,
        errors: &mut Vec<Violation>,
    ) {
        let mut images = Vec::new();
        for draft in drafts {
            for (wire, &(item, position)) in draft.content.iter().zip(&draft.origins) {
                let origin = (&request.items[item].source, position);
                let blocks = match wire {
                    ContentBlockParam::ToolResult(result) => result.content.as_slice(),
                    other => std::slice::from_ref(other),
                };
                for b in blocks {
                    match b {
                        ContentBlockParam::Image(img) => images.push((origin, Some(&img.source))),
                        // Retained native blocks also count toward the request-wide limit.
                        ContentBlockParam::Raw(raw)
                            if raw.get("type").and_then(serde_json::Value::as_str)
                                == Some("image") =>
                        {
                            images.push((origin, None));
                        }
                        _ => {}
                    }
                }
            }
        }
        let limit = self.support.count_limit;
        if let Some(&(origin, _)) = images.get(limit) {
            record(
                errors,
                origin,
                MediaError::Limit {
                    kind: "image count",
                    actual: images.len(),
                    limit,
                },
            );
        }
        let max_side = if images.len() > 20 { 3000 } else { 8000 };
        for (origin, source) in images {
            if let Some(MediaSourceParam::Base64 { media_type, data }) = source
                && let Err(reason) = image_size(media_type, data, max_side)
            {
                record(errors, origin, reason);
            }
        }
    }
}

fn check_limit(kind: &'static str, actual: usize, limit: usize) -> Result<(), MediaError> {
    if actual > limit {
        Err(MediaError::Limit {
            kind,
            actual,
            limit,
        })
    } else {
        Ok(())
    }
}

fn record(
    errors: &mut Vec<Violation>,
    (at, block): (&RequestSourceRef, usize),
    reason: MediaError,
) {
    errors.push(Violation::Media {
        at: at.clone(),
        block,
        reason,
    });
}

fn image_size(mime: &str, data: &str, max_side: usize) -> Result<(), MediaError> {
    let bytes = BASE64_STANDARD
        .decode(data)
        .map_err(|_| MediaError::Invalid("invalid image base64"))?;
    let kind =
        imagesize::image_type(&bytes).map_err(|_| MediaError::Invalid("invalid image header"))?;
    if !matches!(
        (kind, mime),
        (ImageType::Png, "image/png")
            | (ImageType::Gif, "image/gif")
            | (ImageType::Jpeg, "image/jpeg")
            | (ImageType::Webp, "image/webp")
    ) {
        return Err(MediaError::Invalid(
            "image MIME type differs from its header",
        ));
    }
    let ImageSize { width, height } = imagesize::blob_size(&bytes)
        .map_err(|_| MediaError::Invalid("cannot read image dimensions"))?;
    if width == 0 || height == 0 {
        return Err(MediaError::Invalid("image dimensions must be positive"));
    }
    check_limit("longest image side in pixels", width.max(height), max_side)
}

#[cfg(test)]
mod tests {
    use super::super::{Rejection, bundled_catalog, lower, lower_with_catalog};
    use super::*;
    use proptest::prelude::*;
    use verona_content::{
        block::{DocumentBlock, ImageBlock, ToolCallBlock, ToolResultBlock},
        item::Item,
    };
    use verona_provider::request::RequestItem;

    fn image(source: MediaSource) -> ContentBlock {
        ContentBlock::Image(ImageBlock { source })
    }

    fn pdf(pages: u16) -> ContentBlock {
        use lopdf::{Document, Object, dictionary};
        let mut doc = Document::with_version("1.5");
        let tree = doc.new_object_id();
        let kids = (0..pages)
            .map(|_| {
                Object::Reference(doc.add_object(dictionary! {
                    "Type" => "Page", "Parent" => tree,
                }))
            })
            .collect::<Vec<_>>();
        doc.objects.insert(
            tree,
            dictionary! {"Type" => "Pages", "Kids" => kids, "Count" => i64::from(pages),
            "MediaBox" => vec![0.into(),0.into(),100.into(),100.into()]}
            .into(),
        );
        let catalog = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => tree});
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("write test PDF");
        ContentBlock::Document(DocumentBlock {
            source: MediaSource::Base64 {
                media_type: "application/pdf".into(),
                data: BASE64_STANDARD.encode(bytes),
            },
            title: None,
            context: None,
            enable_citations: false,
        })
    }

    fn request(model: &str, items: Vec<ContentBlock>) -> CanonicalRequest {
        let mut req = CanonicalRequest::new(model);
        req.items.push(RequestItem::new("user", Item::user(items)));
        req
    }

    fn reasons(req: &CanonicalRequest) -> Vec<MediaError> {
        let err = lower(req).expect_err("invalid media must fail lowering");
        let Rejection::Violations(violations) = err else {
            panic!("{err:?}")
        };
        violations
            .into_iter()
            .map(|v| match v {
                Violation::Media { reason, .. } => reason,
                other => panic!("unexpected rejection {other:?}"),
            })
            .collect()
    }

    fn inline_image(width: u16, height: u16) -> ContentBlock {
        // A valid GIF logical screen descriptor. Pixel content is never decoded by the validator.
        let mut gif = b"GIF89a".to_vec();
        gif.extend(width.to_le_bytes());
        gif.extend(height.to_le_bytes());
        gif.extend([0, 0, 0, 0x3b]);
        image(MediaSource::Base64 {
            media_type: "image/gif".into(),
            data: BASE64_STANDARD.encode(gif),
        })
    }

    #[test]
    fn checks_pdf_page_totals_across_documents_and_preserves_the_encoded_bytes() {
        let good = pdf(50);
        let mut req = request("claude-haiku-4-5", vec![good.clone(), good.clone()]);
        let native = lower(&req).unwrap();
        let content: serde_json::Value = serde_json::from_slice(&native.body).unwrap();
        let ContentBlock::Document(doc) = good else {
            panic!()
        };
        let MediaSource::Base64 { data, .. } = doc.source else {
            panic!()
        };
        assert_eq!(content["messages"][0]["content"][0]["source"]["data"], data);
        req.items
            .push(RequestItem::new("one-more", Item::user(vec![pdf(1)])));
        assert_eq!(
            reasons(&req),
            [MediaError::Limit {
                kind: "PDF pages",
                actual: 101,
                limit: 100
            }]
        );
        req.model = "claude-opus-5-5".into();
        assert!(lower(&req).is_ok());
        assert!(
            reasons(&request("claude-opus-5-5", vec![pdf(601)])).contains(&MediaError::Limit {
                kind: "PDF pages",
                actual: 601,
                limit: 600
            })
        );
    }

    #[test]
    fn rejects_an_oversized_image_before_decoding_and_reports_its_source() {
        let req = request(
            "claude-sonnet-5-5",
            vec![
                ContentBlock::text("Look"),
                image(MediaSource::Base64 {
                    media_type: "image/png".into(),
                    data: "A".repeat(MAX_IMAGE_BYTES + 1),
                }),
            ],
        );
        assert_eq!(
            lower(&req).unwrap_err(),
            Rejection::Violations(vec![Violation::Media {
                at: "user".into(),
                block: 1,
                reason: MediaError::Limit {
                    kind: "base64 image bytes",
                    actual: MAX_IMAGE_BYTES + 1,
                    limit: MAX_IMAGE_BYTES
                },
            }])
        );
    }

    #[test]
    fn invalid_sources_models_and_assistant_media_are_rejected() {
        let sources = [
            MediaSource::Base64 {
                media_type: "image/svg+xml".into(),
                data: "eA==".into(),
            },
            MediaSource::Base64 {
                media_type: "image/png".into(),
                data: "?".into(),
            },
            MediaSource::Base64 {
                media_type: "image/png".into(),
                data: "eA==".into(),
            },
            MediaSource::Text {
                media_type: "text/plain".into(),
                text: "x".into(),
            },
            MediaSource::File {
                provider: "openai".into(),
                file_id: "file-x".into(),
            },
            MediaSource::Url {
                url: "file:///tmp/file".into(),
            },
        ];
        for source in sources {
            assert!(matches!(
                reasons(&request("claude-opus-5-5", vec![image(source)])).as_slice(),
                [MediaError::Invalid(_)]
            ));
        }
        let img = inline_image(1, 1);
        let bundled = bundled_catalog();
        assert!(!support(&bundled, "unlisted-model").images);
        assert!(!support(&bundled, "unlisted-model").documents);
        assert!(matches!(
            reasons(&request("unlisted-model", vec![img.clone()])).as_slice(),
            [MediaError::Invalid(_)]
        ));
        let mut req = request("claude-opus-5-5", vec![ContentBlock::text("Inspect")]);
        req.items
            .push(RequestItem::new("bad role", Item::assistant(vec![img])));
        req.items.push(RequestItem::new(
            "next",
            Item::user(vec![ContentBlock::text("Next")]),
        ));
        assert!(
            matches!(lower(&req),Err(Rejection::Violations(v)) if matches!(v.as_slice(),[Violation::UnsupportedBlock{kind:"image",..}]))
        );
    }

    #[test]
    fn a_catalog_window_of_a_million_tokens_raises_the_count_limit_to_600() {
        let bundled = bundled_catalog();
        let model = "claude-haiku-4-5";
        let models = bundled.models().cloned().map(|mut m| {
            if m.provider.as_str() == PROVIDER && m.id.as_str() == model {
                m.context_window = BilledTokens::new(1_000_000);
            }
            m
        });
        let catalog = Catalog::new(None, models).unwrap();
        assert_eq!(support(&bundled, model).count_limit, 100);
        assert_eq!(support(&catalog, model).count_limit, 600);

        let pages = request(model, vec![pdf(101)]);
        assert_eq!(
            reasons(&pages),
            [MediaError::Limit {
                kind: "PDF pages",
                actual: 101,
                limit: 100
            }]
        );
        assert!(lower_with_catalog(&pages, &catalog).is_ok());
        assert_eq!(
            lower_with_catalog(&request(model, vec![pdf(601)]), &catalog).unwrap_err(),
            Rejection::Violations(vec![Violation::Media {
                at: "user".into(),
                block: 0,
                reason: MediaError::Limit {
                    kind: "PDF pages",
                    actual: 601,
                    limit: 600
                },
            }])
        );
        let file = image(MediaSource::File {
            provider: PROVIDER.into(),
            file_id: "file-image".into(),
        });
        let images = request(model, vec![file; 101]);
        assert!(matches!(
            reasons(&images).as_slice(),
            [MediaError::Limit {
                kind: "image count",
                actual: 101,
                limit: 100
            }]
        ));
        assert!(lower_with_catalog(&images, &catalog).is_ok());
        assert_eq!(
            lower_with_catalog(&images, &bundled).unwrap_err(),
            lower(&images).unwrap_err()
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]
        #[test]
        fn counts_images_over_the_whole_round_and_checks_inline_dimensions(
            n in prop_oneof![0usize..=22, 96usize..=102, 598usize..=602],
            first in 0usize..610, max_side in prop::sample::select(vec![2999u16,3000,3001,8000,8001]),
            long_context in any::<bool>(),
        ) {
            let model=if long_context {"claude-opus-5-5"} else {"claude-haiku-4-5"};
            let image_limit=if long_context {600} else {100};
            let mut req=request(model,vec![inline_image(max_side,1)]);
            let reference=image(MediaSource::File {provider:PROVIDER.into(),file_id:"file-image".into()});
            let directly=first.min(n);
            req.items[0].item.content.extend(vec![reference.clone();directly]);
            req.items.push(RequestItem::new("call",Item::assistant(vec![ToolCallBlock::new("read1","read",serde_json::json!({})).into()])));
            req.items.push(RequestItem::new("result",Item::user(vec![
                ToolResultBlock::new("read1",vec![reference;n-directly]).into()
            ])));
            let total=n+1;
            let side_limit=if total>20 {3000} else {8000};
            let lowered=lower(&req);
            prop_assert_eq!(lowered.is_ok(),total<=image_limit && usize::from(max_side)<=side_limit);
        }
    }
}
