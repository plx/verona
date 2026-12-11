//! Canonical attachment blocks and bounded previews (#169).

use base64::prelude::{BASE64_STANDARD, Engine as _};
use verona_content::block::{ContentBlock, DocumentBlock, ImageBlock, MediaSource};
use verona_exec::env::{DirEntry, FileKind};
use verona_tools_fs::{
    detect::{self, BinaryCategory, Classification},
    text,
};

use super::{AttachmentError, AttachmentLimits, Mention};

pub(super) struct Body {
    pub(super) digest: Option<String>,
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
    entries: Vec<DirEntry>,
    limits: AttachmentLimits,
) -> Result<Body, AttachmentError> {
    let mut lines = String::new();
    let count = entries.len();
    let mut shown = 0;
    for entry in entries.into_iter().take(limits.directory_entries) {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| AttachmentError::Path(entry.path.clone()))?;
        let marker = match entry.kind {
            FileKind::Dir => "/",
            FileKind::Symlink => "@",
            _ => "",
        };
        let line = format!("{}{marker}\n", serde_json::Value::String(name.into()));
        if line.len() > limits.text_bytes.saturating_sub(lines.len()) {
            break;
        }
        lines.push_str(&line);
        shown += 1;
    }
    Ok(Body {
        digest: None,
        content: Some(ContentBlock::text(lines)),
        truncation: (shown < count)
            .then(|| format!("Showing {shown} of {count} directory entries.")),
    })
}

pub(super) fn body(
    mut bytes: Vec<u8>,
    mention: &Mention,
    limits: AttachmentLimits,
) -> Result<Body, AttachmentError> {
    let clipped = bytes.len() > limits.source_bytes;
    bytes.truncate(limits.source_bytes);
    let digest = (!clipped).then(|| blake3::hash(&bytes).to_hex().to_string());
    let magic = detect::BinaryInfo::identify(&bytes);
    let classification = if matches!(magic.category, BinaryCategory::Image | BinaryCategory::Pdf) {
        Classification::Binary(magic)
    } else {
        detect::classify(&bytes)
    };
    if let Classification::Binary(info) = classification {
        let mime = info.mime_type.unwrap_or("application/octet-stream");
        if !matches!(info.category, BinaryCategory::Image | BinaryCategory::Pdf)
            || matches!(mention, Mention::Selection { .. })
        {
            return Err(AttachmentError::Binary(mime.into()));
        }
        if clipped {
            return Ok(Body {
                digest,
                content: None,
                truncation: Some(format!(
                    "The media body exceeded {} bytes and was omitted.",
                    limits.source_bytes
                )),
            });
        }
        let source = MediaSource::Base64 {
            media_type: mime.into(),
            data: BASE64_STANDARD.encode(&bytes),
        };
        let content = match info.category {
            BinaryCategory::Pdf => ContentBlock::Document(DocumentBlock {
                source,
                title: None,
                context: None,
                enable_citations: false,
            }),
            _ => ContentBlock::Image(ImageBlock { source }),
        };
        return Ok(Body {
            digest,
            content: Some(content),
            truncation: None,
        });
    }
    // A bounded UTF-8 prefix can end in the middle of a code point. Keep the
    // complete characters so the encoding detector doesn't reinterpret them.
    if clipped
        && let Err(error) = std::str::from_utf8(&bytes)
        && error.error_len().is_none()
    {
        bytes.truncate(error.valid_up_to());
    }
    let decoded =
        text::decode(&bytes).map_err(|error| AttachmentError::Binary(error.to_string()))?;
    let normalized = decoded.normalized();
    let mut omitted = clipped;
    let mut preview = if let Mention::Selection { start, end, .. } = mention {
        if *start == 0 || end < start {
            return Err(AttachmentError::Range);
        }
        let mut selected = String::new();
        let mut last = 0;
        for (index, line) in normalized.split_inclusive('\n').enumerate() {
            last = index + 1;
            if last >= *start {
                selected.push_str(line);
            }
            if last == *end {
                // A clipped final line may be incomplete. A newline proves a
                // range ending here was gathered in full.
                omitted = clipped && !line.ends_with('\n');
                break;
            }
        }
        if !clipped && *end > last {
            return Err(AttachmentError::Range);
        }
        selected
    } else {
        normalized.into_owned()
    };
    let cut = truncate(&mut preview, limits.text_bytes);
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

    proptest! {
        #[test]
        fn text_previews_are_original_utf8_prefixes_and_never_exceed_either_limit(
            characters in prop::collection::vec(prop_oneof![Just('a'),Just('é'),Just('鳥'),Just('🐦')], 1..80),
            source_limit in 0usize..100, text_limit in 0usize..100,
        ) {
            let original: String = characters.into_iter().collect();
            let captured = &original.as_bytes()[..original.len().min(source_limit+1)];
            let limits=AttachmentLimits{source_bytes:source_limit,text_bytes:text_limit,..Default::default()};
            let preview=body(captured.to_vec(),&Mention::Path{path:"note".into()},limits).unwrap();
            let Some(ContentBlock::Text(text)) = preview.content else { panic!("text preview") };
            prop_assert!(original.starts_with(&text.text));
            prop_assert!(text.text.len() <= source_limit.min(text_limit));
            prop_assert_eq!(preview.truncation.is_some(),text.text!=original);
            prop_assert_eq!(preview.digest.is_some(),original.len()<=source_limit);
        }
    }
}
