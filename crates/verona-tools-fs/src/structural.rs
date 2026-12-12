//! Shared grammar selection for structural grep and edit (#183).

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use verona_syntax::{outline::Language, structural::Query};
use verona_tools::result::ToolError;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Dialect {
    Rust,
    Python,
}

impl Dialect {
    pub(super) fn schema() -> Value {
        json!({
            "type": "string",
            "enum": ["rust", "python"],
            "description": "Treat the pattern as code in this language. Capture one syntax node with $VALUE or a sequence with $$$ARGS."
        })
    }

    pub(super) fn accepts(self, path: &Path) -> bool {
        let extension = path.extension().and_then(|ext| ext.to_str());
        matches!(
            (self, extension),
            (Self::Rust, Some("rs")) | (Self::Python, Some("py" | "pyi"))
        )
    }

    pub(super) fn query(self, pattern: &str) -> Result<Query, ToolError> {
        let language = match self {
            Self::Rust => Language::Rust,
            Self::Python => Language::Python,
        };
        Query::new(language, pattern)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))
    }
}
