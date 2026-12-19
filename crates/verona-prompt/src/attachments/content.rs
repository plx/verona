//! Canonical attachment blocks and bounded previews (#169).

use base64::prelude::{BASE64_STANDARD, Engine as _};
use verona_content::block::{ContentBlock, DocumentBlock, ImageBlock, MediaSource};
use verona_exec::env::DirectoryPage;
use verona_tools_fs::{
    detect::{self, BinaryCategory, Classification},
    list, text,
};
use verona_types::{Blake3Digest, MediaType};

use super::{AttachmentError, AttachmentLimits, Mention};

pub(super) struct Body {
    pub(super) digest: Option<Blake3Digest>,
    pub(super) content: Option<ContentBlock>,
    pub(super) truncation: Option<String>,
}

fn truncate(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    text.truncate(text.floor_char_boundary(limit));
    true
}

pub(super) fn directory(
    page: DirectoryPage,
    limits: AttachmentLimits,
) -> Result<Body, AttachmentError> {
    let text_bytes = limits.text_bytes.to_usize().unwrap_or(usize::MAX);
    let mut lines = String::new();
    let count = page.entries.len();
    let mut shown = 0;
    for entry in page.entries {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| AttachmentError::Path(entry.path.clone()))?;
        let line = format!(
            "{}{}\n",
            serde_json::Value::String(name.into()),
            list::kind_suffix(entry.kind)
        );
        if line.len() > text_bytes.saturating_sub(lines.len()) {
            break;
        }
        lines.push_str(&line);
        shown += 1;
    }
    Ok(Body {
        digest: None,
        content: Some(ContentBlock::text(lines)),
        truncation: (page.truncated || shown < count)
            .then(|| format!("Showing {shown} of the directory's entries.")),
    })
}

// The block that carries a binary attachment of this category, or `None` when
// the category cannot be attached. A new category must be placed here.
fn media_block(category: BinaryCategory) -> Option<fn(MediaSource) -> ContentBlock> {
    match category {
        BinaryCategory::Image => Some(|source| ContentBlock::Image(ImageBlock { source })),
        BinaryCategory::Pdf => Some(|source| {
            ContentBlock::Document(DocumentBlock {
                source,
                title: None,
                context: None,
                enable_citations: false,
            })
        }),
        BinaryCategory::Archive
        | BinaryCategory::Audio
        | BinaryCategory::Video
        | BinaryCategory::Font
        | BinaryCategory::Document
        | BinaryCategory::Application
        | BinaryCategory::Other => None,
    }
}

pub(super) fn body(
    mut bytes: Vec<u8>,
    mention: &Mention,
    limits: AttachmentLimits,
) -> Result<Body, AttachmentError> {
    let source_bytes = limits.source_bytes.to_usize().unwrap_or(usize::MAX);
    let clipped = bytes.len() > source_bytes;
    let digest = (!clipped).then(|| Blake3Digest::of(&bytes));
    bytes.truncate(source_bytes);
    let magic = detect::BinaryInfo::identify(&bytes);
    let classification = if media_block(magic.category).is_some() {
        Classification::Binary(magic)
    } else {
        detect::classify(&bytes)
    };
    if let Classification::Binary(info) = classification {
        let media_type = info.mime_type.unwrap_or(MediaType::OCTET_STREAM);
        let Some(block) =
            media_block(info.category).filter(|_| !matches!(mention, Mention::Selection { .. }))
        else {
            return Err(AttachmentError::Binary(media_type.into()));
        };
        if clipped {
            return Ok(Body {
                digest,
                content: None,
                truncation: Some(format!(
                    "The media body exceeded {source_bytes} bytes and was omitted."
                )),
            });
        }
        let source = MediaSource::Base64 {
            media_type,
            data: BASE64_STANDARD.encode(&bytes),
        };
        return Ok(Body {
            digest,
            content: Some(block(source)),
            truncation: None,
        });
    }
    let decoded = if clipped {
        text::decode_prefix(&bytes)
    } else {
        text::decode(&bytes).map(|data| data.text)
    }
    .map_err(|error| AttachmentError::Binary(error.to_string()))?;
    let normalized = text::normalize_line_endings(&decoded);
    let mut omitted = clipped;
    let mut preview = if let Mention::Selection { lines, .. } = mention {
        let (start, end) = (lines.start().get(), lines.end().get());
        let mut selected = String::new();
        let mut last = 0;
        for (number, line) in (1..).zip(normalized.split_inclusive('\n')) {
            last = number;
            if last >= start {
                selected.push_str(line);
            }
            if last == end {
                // A clipped final line may be incomplete. A newline proves a
                // range ending here was gathered in full.
                omitted = clipped && !line.ends_with('\n');
                break;
            }
        }
        if !clipped && end > last {
            return Err(AttachmentError::Range);
        }
        selected
    } else {
        normalized.into_owned()
    };
    let cut = truncate(
        &mut preview,
        limits.text_bytes.to_usize().unwrap_or(usize::MAX),
    );
    let truncation = (omitted || cut).then(|| {
        format!(
            "Showing {} UTF-8 text bytes within the attachment limits.",
            preview.len()
        )
    });
    Ok(Body {
        digest,
        content: Some(ContentBlock::text(preview)),
        truncation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_types::ByteSize;

    proptest! {
        #[test]
        fn utf16_previews_never_fabricate_a_truncated_unit_or_surrogate(
            characters in prop::collection::vec(prop_oneof![Just('a'), Just('鳥'), Just('🐦')], 1..48),
            take in 0usize..128, little in any::<bool>(),
        ) {
            let original:String=characters.into_iter().collect();
            let mut encoded=if little {vec![0xff,0xfe]} else {vec![0xfe,0xff]};
            for unit in original.encode_utf16() {
                encoded.extend(if little {unit.to_le_bytes()} else {unit.to_be_bytes()});
            }
            let limit=take % encoded.len();
            let limits=AttachmentLimits{source_bytes:ByteSize::from_len(limit),..Default::default()};
            let preview=body(encoded[..=limit].to_vec(), &Mention::Path{path:"note".into()}, limits).unwrap();
            let Some(ContentBlock::Text(text))=preview.content else {panic!("text preview")};
            let mut used=2;
            let complete:String=original.chars().take_while(|ch|{
                used+=ch.len_utf16()*2;
                used<=limit
            }).collect();
            prop_assert_eq!(text.text,complete);
        }

        #[test]
        fn text_previews_are_original_utf8_prefixes_and_never_exceed_either_limit(
            characters in prop::collection::vec(prop_oneof![Just('a'),Just('é'),Just('鳥'),Just('🐦')], 1..80),
            source_limit in 0usize..100, text_limit in 0usize..100,
        ) {
            let original: String = characters.into_iter().collect();
            let captured = &original.as_bytes()[..original.len().min(source_limit+1)];
            let limits=AttachmentLimits{source_bytes:ByteSize::from_len(source_limit),text_bytes:ByteSize::from_len(text_limit),..Default::default()};
            let preview=body(captured.to_vec(),&Mention::Path{path:"note".into()},limits).unwrap();
            let Some(ContentBlock::Text(text)) = preview.content else { panic!("text preview") };
            prop_assert!(original.starts_with(&text.text));
            prop_assert!(text.text.len() <= source_limit.min(text_limit));
            prop_assert_eq!(preview.truncation.is_some(),text.text!=original);
            prop_assert_eq!(preview.digest.is_some(),original.len()<=source_limit);
        }
    }
}
