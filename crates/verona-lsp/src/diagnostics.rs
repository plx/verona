//! Compare settled diagnostics immediately before and after a file edit (#212).

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use verona_types::Millis;

use crate::client::ClientError;
use crate::manager::{Manager, ManagerError};
use crate::registry::Registry;

/// How a host exposes new diagnostics after an edit.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Leave the language servers idle until diagnostics are enabled.
    #[default]
    Off,
    /// Deliver new diagnostics at the next safe model boundary.
    Auto,
    /// Retain the report for an explicit diagnostics request.
    OnRequest,
}

/// The `[lsp.diagnostics]` settings.
///
/// [`Registry::from_config`] reads them from the execution settings, as it
/// does server definitions: the host layers, plus the project and
/// checkout-local layers once the checkout is trusted. A trusted checkout can
/// therefore turn diagnostics on for the servers it may already define.
/// [`Registry::tools`] is the one `[lsp]` setting that only host settings
/// control.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether and when the model receives the report.
    pub mode: Mode,
    /// Maximum entries displayed from one edit.
    pub limit: NonZeroUsize,
    /// How long diagnostics must remain quiet after a publication, in
    /// milliseconds.
    pub quiet_ms: Millis,
    /// Upper bound in milliseconds for one synchronization and collection,
    /// at least 1.
    pub timeout_ms: Millis<1>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            limit: const { NonZeroUsize::new(10).expect("nonzero") },
            quiet_ms: const { Millis::new(100).expect("in range") },
            timeout_ms: const { Millis::new(5000).expect("in range") },
        }
    }
}

/// New findings for one document. Positions are one-based in displayed messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The edited file.
    pub path: PathBuf,
    /// Bounded, deterministically ordered diagnostic descriptions.
    pub messages: Vec<String>,
    /// Additional new diagnostics beyond the configured limit.
    pub omitted: usize,
}

impl Report {
    /// Human and model readable text for the notice or explicit tool response.
    #[must_use]
    pub fn text(&self) -> String {
        use std::fmt::Write;
        let mut text = format!(
            "New language-server diagnostics for {}:\n{}",
            self.path.display(),
            self.messages.join("\n")
        );
        if self.omitted > 0 {
            let _ = write!(text, "\n{} additional diagnostics omitted.", self.omitted);
        }
        text
    }
}

/// Why the diagnostics for one side of an edit could not be collected.
///
/// A file that no configured server handles, a path that is not a regular
/// file, and a file over 2 MiB or not valid UTF-8 are not failures. For those,
/// [`EditDiagnostics::before`] and [`EditDiagnostics::after`] return `Ok(None)`.
#[derive(Debug, thiserror::Error)]
pub enum CollectionError {
    /// The file's metadata could not be read.
    #[error("could not read the file's metadata")]
    Metadata(#[source] std::io::Error),
    /// The file could not be opened or read.
    #[error("could not read the file")]
    Read(#[source] std::io::Error),
    /// The language server could not be started or did not accept the document.
    #[error("could not synchronize the document with its language server")]
    Synchronize(#[source] ManagerError),
    /// The language server was gone after the document was synchronized.
    #[error("could not reach the language server after synchronizing the document")]
    Client(#[source] ManagerError),
    /// The server disconnected or did not settle a publication for the document.
    #[error("did not receive settled diagnostics from the language server")]
    Wait(#[source] ClientError),
    /// The collection did not finish within the configured deadline.
    #[error("diagnostic collection exceeded its deadline of {} ms", .0.as_millis())]
    Timeout(Duration),
}

/// Baseline the scheduler obtains after authorization and before performing an edit.
#[derive(Debug)]
pub struct Baseline {
    path: PathBuf,
    diagnostics: Vec<Diagnostic>,
}

/// Owns the server sessions used to obtain before/after publications for edits.
#[derive(Debug)]
pub struct EditDiagnostics {
    manager: Manager,
    settings: Settings,
}

impl EditDiagnostics {
    /// Construct a feedback service for the supplied host roots.
    ///
    /// # Errors
    /// Reports invalid workspace directories.
    pub fn new(
        registry: Registry,
        roots: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, ManagerError> {
        let settings = registry.diagnostics;
        let manager = Manager::new(registry, roots)?.with_timeout(settings.deadline());
        Ok(Self { manager, settings })
    }

    /// Obtain the settled baseline. A file that does not exist yet starts with
    /// an empty baseline.
    ///
    /// # Errors
    /// Reports why a file that expects a report has no baseline: an unreadable
    /// file, a server that could not start, accept the document or publish its
    /// diagnostics, or the configured deadline. `Ok(None)` means no report is
    /// expected; [`CollectionError`] lists those cases.
    pub async fn before(&mut self, path: PathBuf) -> Result<Option<Baseline>, CollectionError> {
        if !self.manager.handles(&path) {
            return Ok(None);
        }
        let diagnostics = self.bounded(&path, true).await?;
        Ok(diagnostics.map(|diagnostics| Baseline { path, diagnostics }))
    }

    /// Return the new diagnostics introduced by a successful edit. A successful
    /// clean edit returns an empty report so a host can clear its previous
    /// report. An edit that removed the file expects no report.
    ///
    /// # Errors
    /// Reports the same failures as [`Self::before`].
    pub async fn after(&mut self, baseline: Baseline) -> Result<Option<Report>, CollectionError> {
        let current = self.bounded(&baseline.path, false).await?;
        Ok(current.map(|current| {
            difference(
                baseline.path,
                &baseline.diagnostics,
                current,
                self.settings.limit.get(),
            )
        }))
    }

    async fn bounded(
        &mut self,
        path: &Path,
        before_edit: bool,
    ) -> Result<Option<Vec<Diagnostic>>, CollectionError> {
        let deadline = self.settings.deadline();
        tokio::time::timeout(deadline, self.snapshot(path, before_edit))
            .await
            .map_err(|_| CollectionError::Timeout(deadline))?
    }

    async fn snapshot(
        &mut self,
        path: &Path,
        before_edit: bool,
    ) -> Result<Option<Vec<Diagnostic>>, CollectionError> {
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let meta = match tokio::fs::metadata(path).await {
            Ok(meta) => meta,
            // An edit can create the file, so its baseline is empty. An edit
            // can also delete or move it, which leaves nothing to report.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(before_edit.then(Vec::new));
            }
            Err(error) => return Err(CollectionError::Metadata(error)),
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Ok(None);
        }
        let file = tokio::fs::File::open(path)
            .await
            .map_err(CollectionError::Read)?;
        let mut text = String::new();
        match file.take(MAX_BYTES + 1).read_to_string(&mut text).await {
            Ok(_) => {}
            // Servers receive UTF-8 text, so other encodings are out of scope,
            // like oversized files.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
            Err(error) => return Err(CollectionError::Read(error)),
        }
        // The file may have grown since its metadata was read.
        if u64::try_from(text.len()).map_or(true, |len| len > MAX_BYTES) {
            return Ok(None);
        }
        let uri = self
            .manager
            .synchronize(path, text)
            .await
            .map_err(CollectionError::Synchronize)?;
        let publication = self
            .manager
            .client(path)
            .await
            .map_err(CollectionError::Client)?
            .wait_for_diagnostics(&uri, self.settings.quiet_ms.duration())
            .await
            .map_err(CollectionError::Wait)?;
        Ok(Some(publication.diagnostics))
    }
}

impl Settings {
    /// Maximum duration of one collection, including any wait for shared resources.
    #[must_use]
    pub fn deadline(&self) -> Duration {
        self.timeout_ms.duration()
    }
}

fn identity(d: &Diagnostic) -> (String, String, &'static str, String) {
    let code = match &d.code {
        Some(NumberOrString::Number(n)) => n.to_string(),
        Some(NumberOrString::String(s)) => s.clone(),
        None => String::new(),
    };
    let severity = match d.severity {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "information",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "diagnostic",
    };
    (
        d.source.clone().unwrap_or_default(),
        code,
        severity,
        d.message.clone(),
    )
}

fn difference(
    path: PathBuf,
    before: &[Diagnostic],
    mut after: Vec<Diagnostic>,
    limit: usize,
) -> Report {
    // Cancel exact matches first, then cancel moved occurrences of the same
    // diagnostic. An inserted line alone should never announce the whole file.
    let mut prior = BTreeMap::new();
    for d in before {
        let positions = prior.entry(identity(d)).or_insert_with(BTreeMap::new);
        *positions
            .entry((d.range.start.line, d.range.start.character))
            .or_insert(0_usize) += 1;
    }
    after.sort_by(|a, b| {
        (a.range.start.line, a.range.start.character, &a.message)
            .cmp(&(b.range.start.line, b.range.start.character, &b.message))
            .then_with(|| identity(a).cmp(&identity(b)))
    });
    after.retain(|d| {
        let Some(positions) = prior.get_mut(&identity(d)) else {
            return true;
        };
        let Some(count) = positions.get_mut(&(d.range.start.line, d.range.start.character)) else {
            return true;
        };
        if *count == 0 {
            return true;
        }
        *count -= 1;
        false
    });
    let mut remaining: BTreeMap<_, usize> = prior
        .into_iter()
        .map(|(key, counts)| (key, counts.into_values().sum()))
        .collect();
    after.retain(|d| {
        let Some(count) = remaining.get_mut(&identity(d)) else {
            return true;
        };
        if *count == 0 {
            return true;
        }
        *count -= 1;
        false
    });
    let omitted = after.len().saturating_sub(limit);
    let messages = after
        .iter()
        .take(limit)
        .map(|d| {
            let (_, _, severity, message) = identity(d);
            let text: String = message.chars().take(512).collect();
            format!(
                "{}:{} {severity}: {text}",
                u64::from(d.range.start.line) + 1,
                u64::from(d.range.start.character) + 1
            )
        })
        .collect();
    Report {
        path,
        messages,
        omitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{Position, Range};
    use proptest::prelude::*;

    fn diagnostic(line: u32, message: &str) -> Diagnostic {
        let start = Position::new(line, 0);
        Diagnostic::new_simple(Range::new(start, start), message.into())
    }

    proptest! {
        #[test]
        fn moving_existing_findings_and_reordering_publications_does_not_change_the_new_count(
            old in prop::collection::vec(0u32..80,0..30), added in 0usize..30,
            shift in 0u32..30, cap in 1usize..16,
        ) {
            let before: Vec<_> = old.iter().map(|line|diagnostic(*line,"old")).collect();
            let mut after: Vec<_> = old.iter().rev().map(|line|diagnostic(*line+shift,"old")).collect();
            after.extend((0..u32::try_from(added).unwrap()).map(|line|diagnostic(line,"new")));
            let report = difference("fixture.c".into(), &before, after, cap);
            prop_assert_eq!(report.messages.len(), added.min(cap));
            prop_assert_eq!(report.omitted, added.saturating_sub(cap));
            prop_assert!(report.messages.iter().all(|s| s.ends_with("new")));
        }
    }

    #[test]
    fn settings_read_quiet_ms_from_zero_and_timeout_ms_from_one() {
        let read = |value| serde_json::from_value::<Settings>(value);
        let settings = read(serde_json::json!({"quiet_ms": 0, "timeout_ms": 1})).unwrap();
        assert_eq!(settings.quiet_ms.duration(), Duration::ZERO);
        assert_eq!(settings.deadline(), Duration::from_millis(1));
        let settings = read(serde_json::json!({"timeout_ms": u64::MAX})).unwrap();
        assert_eq!(settings.deadline(), Duration::from_millis(u64::MAX));
        assert_eq!(Settings::default().deadline(), Duration::from_secs(5));
        let error = read(serde_json::json!({"timeout_ms": 0})).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("expected a whole number of milliseconds, at least 1"),
            "{error}"
        );
    }

    #[test]
    fn duplicate_messages_keep_the_new_occurrence_and_distinguish_the_source() {
        let before = vec![diagnostic(10, "mismatch")];
        let mut extra = diagnostic(10, "mismatch");
        extra.source = Some("another checker".into());
        let after = vec![diagnostic(5, "mismatch"), diagnostic(10, "mismatch"), extra];
        let report = difference("file".into(), &before, after, 10);
        assert_eq!(
            report.messages,
            ["6:1 diagnostic: mismatch", "11:1 diagnostic: mismatch"]
        );
    }
}
