//! What a tool call returns: a result for the model and the client, or an
//! error that lowers to one.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.
//!
//! A [`ToolResult`] keeps the model-facing content separate from the
//! client-facing rendering, so a tool can show the user a diff while telling
//! the model only what it needs. A [`ToolError`] always lowers to a result
//! with the error flag set: the model sees every failure as a tool result,
//! never as a broken protocol.

mod native;

pub use native::{
    CheckedEvidence, EffectCertainty, ExecutionObservation, ExecutionStatus, NativeResult,
    SourceCompleteness, SuccessContract,
};

use std::error::Error;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_types::MediaType;

/// One block of model-facing content in a tool result.
///
/// This is the tool layer's own small block set. The adapters lower it to
/// each provider's tool-result content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// An image, base64-encoded.
    Image {
        /// The IANA media type, such as `image/png`.
        ///
        /// Read leniently: results recorded before this field had a type
        /// may hold text that does not validate, and must still load and
        /// keep their bytes. Such a value matches no media type. See
        /// [`MediaType::deserialize_recorded`].
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        media_type: MediaType,
        /// The image bytes, base64-encoded.
        data: String,
    },
    /// An inline document, base64-encoded.
    Document {
        /// The document's media type, read leniently as an image's is.
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        media_type: MediaType,
        /// The bytes of the returned document.
        data: String,
        /// The display filename.
        title: String,
    },
}

impl ToolContent {
    /// A text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// An image block from a media type and base64 data.
    #[must_use]
    pub fn image(media_type: MediaType, data: impl Into<String>) -> Self {
        Self::Image {
            media_type,
            data: data.into(),
        }
    }

    /// The text of a text block, or `None` for any other block.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            Self::Image { .. } | Self::Document { .. } => None,
        }
    }
}

/// The change to one file, as a unified diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    /// The file's path as the tool reported it.
    pub path: String,
    /// The change in unified diff format.
    pub unified: String,
}

impl FileDiff {
    /// A diff for one file.
    #[must_use]
    pub fn new(path: impl Into<String>, unified: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            unified: unified.into(),
        }
    }
}

/// A client-facing rendering of a result. The model never sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientRendering {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// Markdown.
    Markdown {
        /// The Markdown source.
        text: String,
    },
    /// Changes to one or more files.
    Diff {
        /// One entry per changed file, in the order the tool made them.
        files: Vec<FileDiff>,
    },
}

/// The result of a tool call.
///
/// `content` is what the model sees. `structured` is an optional
/// machine-readable value, which should match the tool's output schema when
/// it declares one. `rendering` is for the client only. `is_error` marks a
/// failed call; the content then explains the failure to the model.
///
/// ```
/// use verona_tools::result::{ClientRendering, FileDiff, ToolResult};
///
/// let result = ToolResult::text("Edited src/lib.rs.").with_rendering(ClientRendering::Diff {
///     files: vec![FileDiff::new("src/lib.rs", "@@ -1 +1 @@\n-old\n+new\n")],
/// });
/// assert!(!result.is_error);
/// assert_eq!(result.joined_text(), "Edited src/lib.rs.");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// Forces construction through `ToolResult::new` and its shorthands outside
// this crate.
#[non_exhaustive]
pub struct ToolResult {
    /// Model-facing content, in order.
    pub content: Vec<ToolContent>,
    /// Local MCP tool that supplied these untrusted contents, including
    /// resource adapters. Its server is the registry's host-assigned origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tool: Option<String>,
    /// An optional structured value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    /// An optional client-facing rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendering: Option<ClientRendering>,
    /// Whether the call failed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Host-owned evidence and execution facts for a settled native mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Box<NativeResult>>,
    /// Transient facts from a trusted host callback, never deserialized.
    #[serde(skip)]
    pub observation: Option<Box<ExecutionObservation>>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl ToolResult {
    /// A successful result with the given content blocks.
    #[must_use]
    pub fn new(content: Vec<ToolContent>) -> Self {
        Self {
            content,
            mcp_tool: None,
            structured: None,
            rendering: None,
            is_error: false,
            native: None,
            observation: None,
        }
    }

    /// A successful result with one text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(vec![ToolContent::text(text)])
    }

    /// A failed result with one text block explaining the failure to the
    /// model. Use this when a call ran but did not succeed in the tool's own
    /// terms; return a [`ToolError`] when it could not run.
    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self::text(text).with_error(true)
    }

    /// Sets the structured value.
    #[must_use]
    pub fn with_structured(mut self, value: Value) -> Self {
        self.structured = Some(value);
        self
    }

    /// Sets the client rendering.
    #[must_use]
    pub fn with_rendering(mut self, rendering: ClientRendering) -> Self {
        self.rendering = Some(rendering);
        self
    }

    /// Sets the error flag.
    #[must_use]
    pub fn with_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    /// The text blocks joined by newlines. Other blocks are skipped.
    #[must_use]
    pub fn joined_text(&self) -> String {
        self.content
            .iter()
            .filter_map(ToolContent::as_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl From<ToolError> for ToolResult {
    fn from(error: ToolError) -> Self {
        error.into_result()
    }
}

/// The failure behind a [`ToolError`], kept for the host.
///
/// It dereferences to the failure, so `source()` on the [`ToolError`] returns
/// the original error and the host can downcast it. Two causes are equal only
/// when they are the same failure, because an arbitrary error has no equality
/// of its own.
#[derive(Clone, Debug)]
pub struct ErrorCause(Arc<dyn Error + Send + Sync>);

impl ErrorCause {
    fn new(cause: impl Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(cause))
    }
}

impl Deref for ErrorCause {
    type Target = dyn Error + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl PartialEq for ErrorCause {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ErrorCause {}

/// Why a tool call could not run to completion.
///
/// Every variant lowers to a model-visible result with the error flag set,
/// through [`ToolError::into_result`] or `From<ToolError> for ToolResult`.
/// The `Display` text is the same text the model sees. The `source()` is for
/// the host only, because it can hold text that the model must not see. A tool
/// puts a cause that the model should see in the message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    /// The arguments did not fit the tool's input.
    #[error("Invalid arguments: {message}")]
    InvalidArguments {
        /// What was wrong, written for the model.
        message: String,
    },
    /// A permission check refused the call.
    #[error("Permission denied: {reason}")]
    PermissionDenied {
        /// Why, written for the model.
        reason: String,
    },
    /// The call ran past its time limit.
    #[error("The tool call timed out after {after:?}.")]
    Timeout {
        /// The limit that was reached.
        after: Duration,
        /// What the call was waiting for, if the tool reports it.
        source: Option<ErrorCause>,
    },
    /// The call was cancelled before it finished.
    #[error("The tool call was cancelled before it finished.")]
    Cancelled,
    /// The call failed for any other reason.
    #[error("{message}")]
    Failed {
        /// What went wrong, written for the model.
        message: String,
        /// The failure that the message leaves out, if the tool reports it.
        source: Option<ErrorCause>,
    },
}

impl ToolError {
    /// An [`InvalidArguments`](Self::InvalidArguments) error.
    #[must_use]
    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::InvalidArguments {
            message: message.into(),
        }
    }

    /// A [`PermissionDenied`](Self::PermissionDenied) error.
    #[must_use]
    pub fn permission_denied(reason: impl Into<String>) -> Self {
        Self::PermissionDenied {
            reason: reason.into(),
        }
    }

    /// A [`Timeout`](Self::Timeout) error.
    #[must_use]
    pub const fn timeout(after: Duration) -> Self {
        Self::Timeout {
            after,
            source: None,
        }
    }

    /// A [`Timeout`](Self::Timeout) error that keeps `cause` as its source.
    #[must_use]
    pub fn timeout_with_cause(after: Duration, cause: impl Error + Send + Sync + 'static) -> Self {
        Self::Timeout {
            after,
            source: Some(ErrorCause::new(cause)),
        }
    }

    /// A [`Failed`](Self::Failed) error.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            source: None,
        }
    }

    /// A [`Failed`](Self::Failed) error that keeps `cause` as its source.
    #[must_use]
    pub fn failed_with_cause(
        message: impl Into<String>,
        cause: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self::Failed {
            message: message.into(),
            source: Some(ErrorCause::new(cause)),
        }
    }

    /// Lowers the error to the result the model sees: one text block with
    /// the error's message, and the error flag set. The source is left out.
    #[must_use]
    pub fn into_result(self) -> ToolResult {
        ToolResult::error(self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn every_error_lowers_to_a_model_visible_error_result() {
        let cases = [
            (
                ToolError::invalid_arguments("`path` must be a string"),
                "Invalid arguments: `path` must be a string",
            ),
            (
                ToolError::permission_denied("writes outside the workspace are not allowed"),
                "Permission denied: writes outside the workspace are not allowed",
            ),
            (
                ToolError::timeout(Duration::from_secs(30)),
                "The tool call timed out after 30s.",
            ),
            (
                ToolError::Cancelled,
                "The tool call was cancelled before it finished.",
            ),
            (ToolError::failed("disk full"), "disk full"),
        ];
        for (error, expected) in cases {
            let result = ToolResult::from(error);
            assert!(result.is_error, "{expected}");
            assert_eq!(result.content, vec![ToolContent::text(expected)]);
            assert_eq!(result.structured, None);
            assert_eq!(result.rendering, None);
        }
    }

    #[test]
    fn a_cause_is_the_source_and_stays_out_of_the_models_result() {
        #[derive(Debug, thiserror::Error)]
        #[error("private detail")]
        struct Cause;

        for (error, expected) in [
            (
                ToolError::failed_with_cause("no answer", Cause),
                "no answer",
            ),
            (
                ToolError::timeout_with_cause(Duration::from_secs(30), Cause),
                "The tool call timed out after 30s.",
            ),
        ] {
            let source = error.source().expect("the cause");
            assert!(source.is::<Cause>(), "{source:?}");
            assert_eq!(error, error.clone());
            assert_eq!(error.into_result(), ToolResult::error(expected));
        }
        let failed = || ToolError::failed_with_cause("no answer", Cause);
        assert_ne!(failed(), failed());
        assert_ne!(failed(), ToolError::failed("no answer"));
        assert!(ToolError::failed("no answer").source().is_none());
    }

    #[test]
    fn result_serde_round_trips_and_omits_empty_fields() {
        let plain = ToolResult::text("ok");
        let json = serde_json::to_value(&plain).expect("serializes");
        assert_eq!(json, json!({"content": [{"type": "text", "text": "ok"}]}));

        let full = ToolResult::new(vec![
            ToolContent::text("done"),
            ToolContent::image(MediaType::IMAGE_PNG, "iVBORw0KGgo="),
        ])
        .with_structured(json!({"lines": 3}))
        .with_rendering(ClientRendering::Diff {
            files: vec![FileDiff::new("a.txt", "-a\n+b\n")],
        })
        .with_error(true);
        let json = serde_json::to_value(&full).expect("serializes");
        assert_eq!(
            json,
            json!({
                "content": [
                    {"type": "text", "text": "done"},
                    {"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo="},
                ],
                "structured": {"lines": 3},
                "rendering": {"kind": "diff", "files": [{"path": "a.txt", "unified": "-a\n+b\n"}]},
                "is_error": true,
            })
        );
        let back: ToolResult = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, full);
    }

    #[test]
    fn recorded_unstructured_and_mcp_results_keep_their_exact_bytes() {
        for fixture in [
            r#"{"content":[{"type":"text","text":"ok"}]}"#,
            r#"{"content":[{"type":"text","text":"example"}],"mcp_tool":"notes","structured":{"native":{"evidence":{"retention":"object"}}}}"#,
        ] {
            let original: ToolResult = serde_json::from_str(fixture).unwrap();
            assert!(original.native.is_none());
            assert_eq!(serde_json::to_string(&original).unwrap(), fixture);
            let reported = original
                .clone()
                .with_execution(ExecutionStatus::Success, EffectCertainty::Known);
            assert_eq!(serde_json::to_string(&reported).unwrap(), fixture);
            assert_eq!(reported.after_call(None), original);
        }
    }

    #[test]
    fn recorded_media_types_keep_their_bytes() {
        let json = r#"{"content":[{"type":"image","media_type":"png","data":""},{"type":"document","media_type":"Application/PDF","data":"","title":"a.pdf"}]}"#;
        let result: ToolResult = serde_json::from_str(json).expect("a recorded result loads");
        assert_eq!(serde_json::to_string(&result).expect("serializes"), json);
        let [
            ToolContent::Image { media_type, .. },
            ToolContent::Document {
                media_type: pdf, ..
            },
        ] = result.content.as_slice()
        else {
            panic!("expected an image and a document");
        };
        assert_eq!(media_type.essence(), None);
        assert!(pdf.is(&MediaType::APPLICATION_PDF));
    }

    #[test]
    fn joined_text_skips_other_blocks() {
        let result = ToolResult::new(vec![
            ToolContent::text("one"),
            ToolContent::image(MediaType::IMAGE_PNG, ""),
            ToolContent::text("two"),
        ]);
        assert_eq!(result.joined_text(), "one\ntwo");
    }
}
