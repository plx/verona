//! Paged PDF and Jupyter notebook reads through the filesystem tool (#227).

use std::{path::Path, time::SystemTime};

use serde_json::{Value, json};
use tokio::sync::Semaphore;
use verona_exec::env::{EnvError, Environment, ResolvedPath};
use verona_tools::{
    context::ToolContext,
    result::{ClientRendering, ToolContent, ToolError, ToolResult},
};
use verona_types::ByteSize;

use crate::state::{FileSnapshot, FileStateTracker, ReadRange};

mod notebook;
mod pdf;

pub use pdf::{extract_pdf_text, pdf_page_count, pdf_text_matches};

const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
static WORKERS: Semaphore = Semaphore::const_new(2);

/// The error for a document over [`MAX_INPUT_BYTES`].
fn too_large() -> ToolError {
    ToolError::failed(format!(
        "document exceeds the {} input limit",
        ByteSize::from_len(MAX_INPUT_BYTES)
    ))
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Pdf,
    Notebook,
}

impl Kind {
    pub(crate) fn identify(path: &Path, prefix: &[u8]) -> Option<Self> {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if prefix.starts_with(b"%PDF-") || ext.eq_ignore_ascii_case("pdf") {
            Some(Self::Pdf)
        } else if ext.eq_ignore_ascii_case("ipynb") {
            Some(Self::Notebook)
        } else {
            None
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Notebook => "notebook",
        }
    }
}

pub(crate) async fn read_bytes(
    env: &dyn Environment,
    path: &Path,
    length: u64,
) -> Result<Vec<u8>, ToolError> {
    if length > MAX_INPUT_BYTES as u64 {
        return Err(too_large());
    }
    let bytes = match env.read_prefix(path, MAX_INPUT_BYTES + 1).await {
        Err(EnvError::Unsupported { .. }) => env.read(path).await,
        other => other,
    }
    .map_err(|e| ToolError::failed(e.describe(env.roots())))?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

pub(crate) struct Input {
    pub kind: Kind,
    pub path: ResolvedPath,
    /// The display path of `path`, for the client.
    pub shown: String,
    pub bytes: Vec<u8>,
    pub modified: Option<SystemTime>,
}

struct View {
    content: Vec<ToolContent>,
    total: usize,
    returned: usize,
    truncated: bool,
}

impl Input {
    pub(crate) async fn render(
        self,
        ctx: &ToolContext,
        offset: usize,
        limit: usize,
        max_text: ByteSize,
        tracker: &FileStateTracker,
    ) -> Result<ToolResult, ToolError> {
        // A budget larger than memory can hold leaves the text uncut.
        let max_text = max_text.to_usize().unwrap_or(usize::MAX);
        if self.bytes.len() > MAX_INPUT_BYTES {
            return Err(too_large());
        }
        let token = ctx.cancellation().clone();
        let permit = tokio::select! {
            () = token.cancelled() => return Err(ToolError::Cancelled),
            permit = WORKERS.acquire() => permit.map_err(|e|ToolError::failed(e.to_string()))?,
        };
        let kind = self.kind;
        let path = self.path;
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let (snapshot, view) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if token.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let snapshot = FileSnapshot::new(&self.bytes, self.modified);
            let view = match kind {
                Kind::Pdf => pdf::read(self.bytes, title, offset, limit)?,
                Kind::Notebook => notebook::read(&self.bytes, offset, limit, max_text)?,
            };
            Ok((snapshot, view))
        })
        .await
        .map_err(|e| ToolError::failed(format!("document worker failed: {e}")))??;
        ctx.check_cancelled()?;
        let last = offset.saturating_sub(1) + view.returned;
        let summary = format!(
            "{} ({} {} of {}, starting at {})",
            self.shown,
            view.returned,
            if matches!(kind, Kind::Pdf) {
                "pages"
            } else {
                "cells"
            },
            view.total,
            offset
        );
        let result = ToolResult::new(view.content)
            .with_structured(json!({"path":path.as_path(),"format":kind.name(),"first":offset,"returned":view.returned,"total":view.total,"truncated":view.truncated || offset > 1 || last < view.total}))
            .with_rendering(ClientRendering::Text { text: summary });
        // A rendered notebook omits metadata and a sliced PDF omits pages.
        tracker.record_read(&path, snapshot, ReadRange::DocumentView);
        Ok(result)
    }
}

fn selected(
    total: usize,
    offset: usize,
    limit: usize,
) -> Result<std::ops::Range<usize>, ToolError> {
    if offset > total && !(offset == 1 && total == 0) {
        return Err(ToolError::invalid_arguments(format!(
            "offset {offset} is past the document's {total} pages or cells"
        )));
    }
    let first = offset - 1;
    Ok(first..first.saturating_add(limit).min(total))
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "path":{"type":"string"},"format":{"enum":["pdf","notebook"]},
        "first":{"type":"integer"},"returned":{"type":"integer"},"total":{"type":"integer"},"truncated":{"type":"boolean"}
    },"required":["path","format","first","returned","total","truncated"],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn page_windows_never_escape_the_document(total in 0usize..4097, offset in 1usize..5000, limit in prop_oneof![1usize..10000,Just(usize::MAX)]) {
            match selected(total,offset,limit) {
                Ok(window) => {
                    prop_assert_eq!(window.start,offset-1);
                    prop_assert!(window.start <= window.end && window.end <= total && window.len() <= limit);
                    prop_assert_eq!(window.len(),limit.min(total - window.start));
                }
                Err(_) => prop_assert!(offset > total && (total != 0 || offset != 1))
            }
        }
    }
}
