//! Scrub tool content and renderings before they reach the journal or spill store (#165).

use std::borrow::Cow;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::Value;
use verona_telemetry::init::{Redact, SecretList};
use verona_tools::result::{ClientRendering, ToolContent, ToolResult};
use verona_types::MediaType;
use verona_types::secret::REDACTED;

pub(super) fn result(secrets: &SecretList, mut output: ToolResult) -> ToolResult {
    if secrets.is_empty() {
        return output;
    }
    // These matches name every variant, so a new content type or rendering
    // fails to compile here until it has its own credential scan.
    for part in &mut output.content {
        match part {
            ToolContent::Text { text } => redact_string(secrets, text),
            ToolContent::Image { media_type, data } => {
                if attachment_matches(secrets, media_type, data) {
                    *part = ToolContent::text(REDACTED);
                }
            }
            ToolContent::Document {
                media_type,
                data,
                title,
            } => {
                if attachment_matches(secrets, media_type, data) {
                    *part = ToolContent::text(REDACTED);
                } else {
                    redact_string(secrets, title);
                }
            }
        }
    }
    if let Some(value) = &mut output.structured {
        redact_json(secrets, value);
    }
    match &mut output.rendering {
        Some(ClientRendering::Text { text } | ClientRendering::Markdown { text }) => {
            redact_string(secrets, text);
        }
        Some(ClientRendering::Diff { files }) => {
            for file in files {
                redact_string(secrets, &mut file.path);
                redact_string(secrets, &mut file.unified);
            }
        }
        None => {}
    }
    output
}

// Binary attachments cannot be rewritten while preserving their format.
fn attachment_matches(secrets: &SecretList, media_type: &MediaType, data: &str) -> bool {
    if secrets.contains_bytes(media_type.as_str().as_bytes())
        || secrets.contains_bytes(data.as_bytes())
    {
        return true;
    }
    let Ok(bytes) = BASE64_STANDARD.decode(data) else {
        return true;
    };
    let pdf = media_type.is(&MediaType::APPLICATION_PDF) || bytes.starts_with(b"%PDF-");
    secrets.contains_bytes(&bytes)
        || (pdf
            && verona_tools_fs::documents::pdf_text_matches(&bytes, |page| {
                secrets.contains_bytes(page.as_bytes())
            })
            .unwrap_or(true))
}

fn redact_string(secrets: &SecretList, value: &mut String) {
    if let Cow::Owned(clean) = secrets.redact(value) {
        *value = clean;
    }
}

/// Checked evidence cannot be edited to remove a credential. Match decoded
/// fields as well as raw JSON escapes and credentials spanning several fields.
pub(super) fn restricted(secrets: &SecretList, value: &Value) -> bool {
    if secrets.is_empty() {
        return false;
    }
    let mut clean = value.clone();
    redact_json(secrets, &mut clean);
    clean != *value || secrets.contains_bytes(value.to_string().as_bytes())
}

fn redact_json(secrets: &SecretList, value: &mut Value) {
    match value {
        Value::String(text) => redact_string(secrets, text),
        Value::Array(values) => {
            for value in values {
                redact_json(secrets, value);
            }
        }
        Value::Object(object) => {
            for (mut key, mut value) in std::mem::take(object) {
                redact_string(secrets, &mut key);
                while object.contains_key(&key) {
                    key.push('_');
                }
                redact_json(secrets, &mut value);
                object.insert(key, value);
            }
        }
        _ => {
            if let Cow::Owned(clean) = secrets.redact(&value.to_string()) {
                *value = Value::String(clean);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_tools::result::FileDiff;
    use verona_types::secret::Secret;

    proptest::proptest! {
        #[test]
        fn nested_outputs_preserve_other_text_and_withhold_registered_values(
            token in "[a-z0-9]{1,32}", copies in 1usize..8,
        ) {
            let secret = format!("fixture_{token}");
            let repeated = vec![secret.as_str(); copies].join(";");
            let marker = vec![REDACTED; copies].join(";");
            let secrets = SecretList::new();
            secrets.add_credential(&Secret::new(secret.as_str()));
            let output = ToolResult::text(format!("before {repeated} after"))
                .with_structured(serde_json::json!([{secret.clone(): [repeated]}]));
            let clean = result(&secrets, output);
            let expected = format!("before {marker} after");
            proptest::prop_assert_eq!(clean.content[0].as_text(), Some(expected.as_str()));
            proptest::prop_assert_eq!(&clean.structured.unwrap()[0][REDACTED][0], &Value::String(marker));
        }
    }

    #[test]
    fn documents_redact_titles_and_withhold_matching_metadata_bytes_or_extracted_pdf_text() {
        fn document(media_type: &str, data: &str, title: &str) -> ToolContent {
            ToolContent::Document {
                media_type: MediaType::new(media_type).unwrap(),
                data: data.into(),
                title: title.into(),
            }
        }
        let secrets = SecretList::new();
        secrets.add_credential(&Secret::new("demo"));
        let safe = BASE64_STANDARD.encode(b"safe bytes");
        let raw = BASE64_STANDARD.encode(b"binary credential: demo");
        let mut pdf =
            include_bytes!("../../../verona-tools-fs/tests/fixtures/three-pages.pdf").to_vec();
        let from = b"(second page text)";
        let offset = pdf
            .windows(from.len())
            .position(|bytes| bytes == from)
            .unwrap();
        pdf[offset..offset + from.len()].copy_from_slice(b"<64656d6f>        ");
        assert!(!secrets.contains_bytes(&pdf));
        let encoded_pdf = BASE64_STANDARD.encode(&pdf);
        assert!(
            verona_tools_fs::documents::extract_pdf_text(&encoded_pdf)
                .unwrap()
                .contains("demo")
        );
        let output = ToolResult::new(vec![
            document("text/plain", &safe, "demo.txt"),
            document("application/demo", &safe, "clean"),
            document("text/plain", &raw, "clean"),
            document("text/plain", "demo", "clean"),
            document("application/pdf", &encoded_pdf, "clean.pdf"),
        ]);
        let clean = result(&secrets, output);
        assert_eq!(
            clean.content[0],
            document("text/plain", &safe, "[REDACTED].txt")
        );
        for part in &clean.content[1..] {
            assert_eq!(part.as_text(), Some(REDACTED));
        }
    }

    #[test]
    fn redact_structured_keys_text_rendering_and_embedded_image_metadata() {
        let secrets = SecretList::new();
        secrets.add_credential(&Secret::new("fake_token"));
        let input = ToolResult::new(vec![
            ToolContent::text("a fake_token b"),
            ToolContent::image(
                MediaType::IMAGE_PNG,
                BASE64_STANDARD.encode(b"\xff note=fake_token"),
            ),
            ToolContent::image(MediaType::IMAGE_PNG, "aGVsbG8="),
        ])
        .with_structured(serde_json::json!({"nested":[{"fake_token":"fake_token"}]}))
        .with_rendering(ClientRendering::Diff {
            files: vec![FileDiff::new("fake_token.txt", "+fake_token")],
        });
        let clean = result(&secrets, input);
        assert_eq!(clean.content[0].as_text(), Some("a [REDACTED] b"));
        assert_eq!(clean.content[1].as_text(), Some(REDACTED));
        assert_eq!(
            clean.content[2],
            ToolContent::image(MediaType::IMAGE_PNG, "aGVsbG8=")
        );
        assert_eq!(
            clean.structured.as_ref().unwrap()["nested"][0][REDACTED],
            REDACTED
        );
        assert!(
            !serde_json::to_string(&clean)
                .unwrap()
                .contains("fake_token")
        );
    }

    #[test]
    fn every_content_and_rendering_variant_keeps_its_redaction() {
        use crate::r#loop::{FIXTURE_SECRET, every_tool_output};

        let secrets = SecretList::new();
        secrets.add_credential(&Secret::new(FIXTURE_SECRET));
        let content = vec![
            ToolContent::text("text [REDACTED]"),
            // The image's decoded bytes hold the credential, so it is withheld.
            ToolContent::text(REDACTED),
            ToolContent::Document {
                media_type: MediaType::TEXT_PLAIN,
                data: BASE64_STANDARD.encode("plain document"),
                title: "[REDACTED].txt".into(),
            },
        ];
        let renderings = [
            ClientRendering::Text {
                text: "text [REDACTED]".into(),
            },
            ClientRendering::Markdown {
                text: "*[REDACTED]*".into(),
            },
            ClientRendering::Diff {
                files: vec![FileDiff::new("[REDACTED].rs", "+[REDACTED]\n")],
            },
        ];
        let results = every_tool_output();
        assert_eq!(results.len(), renderings.len());
        for (output, rendering) in results.into_iter().zip(renderings) {
            let clean = result(&secrets, output);
            assert_eq!(clean.content, content);
            assert_eq!(clean.rendering, Some(rendering));
        }
    }
}
