//! Scrub tool content and renderings before they reach the journal or spill store (#165).

use std::borrow::Cow;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::Value;
use verona_telemetry::init::{REDACTED, Redact, SecretList};
use verona_tools::result::{ClientRendering, ToolContent, ToolResult};

pub(super) fn result(secrets: &SecretList, mut output: ToolResult) -> ToolResult {
    if secrets.is_empty() {
        return output;
    }
    for part in &mut output.content {
        match part {
            ToolContent::Text { text } => redact_string(secrets, text),
            ToolContent::Image { media_type, data } => {
                // Replacing bytes would produce an invalid image. Withhold a
                // matching attachment, including metadata embedded in its bytes.
                if matches!(secrets.redact(data), Cow::Owned(_))
                    || matches!(secrets.redact(media_type), Cow::Owned(_))
                    || BASE64_STANDARD
                        .decode(data)
                        .is_ok_and(|bytes| secrets.contains_bytes(&bytes))
                {
                    *part = ToolContent::text(REDACTED);
                }
            }
            _ => {}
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
        _ => {}
    }
    output
}

fn redact_string(secrets: &SecretList, value: &mut String) {
    if let Cow::Owned(clean) = secrets.redact(value) {
        *value = clean;
    }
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

    proptest::proptest! {
        #[test]
        fn nested_outputs_preserve_other_text_and_withhold_registered_values(
            token in "[a-z0-9]{1,32}", copies in 1usize..8,
        ) {
            let secret = format!("fixture_{token}");
            let repeated = vec![secret.as_str(); copies].join(";");
            let marker = vec![REDACTED; copies].join(";");
            let secrets = SecretList::new();
            secrets.add_credential(&secret);
            let output = ToolResult::text(format!("before {repeated} after"))
                .with_structured(serde_json::json!([{secret.clone(): [repeated]}]));
            let clean = result(&secrets, output);
            let expected = format!("before {marker} after");
            proptest::prop_assert_eq!(clean.content[0].as_text(), Some(expected.as_str()));
            proptest::prop_assert_eq!(&clean.structured.unwrap()[0][REDACTED][0], &Value::String(marker));
        }
    }

    #[test]
    fn redact_structured_keys_text_rendering_and_embedded_image_metadata() {
        let secrets = SecretList::new();
        secrets.add_credential("fake_token");
        let input = ToolResult::new(vec![
            ToolContent::text("a fake_token b"),
            ToolContent::image("image/png", BASE64_STANDARD.encode(b"\xff note=fake_token")),
            ToolContent::image("image/png", "aGVsbG8="),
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
            ToolContent::image("image/png", "aGVsbG8=")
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
}
