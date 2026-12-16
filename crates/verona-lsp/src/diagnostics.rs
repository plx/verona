//! Compare settled diagnostics immediately before and after a file edit (#212).

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use verona_types::Millis;

use crate::manager::{Error, Manager};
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

/// Host-owned lsp.diagnostics settings.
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
            limit: NonZeroUsize::new(10).expect("nonzero"),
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
    ) -> Result<Self, Error> {
        let settings = registry.diagnostics;
        let manager = Manager::new(registry, roots)?.with_timeout(settings.deadline());
        Ok(Self { manager, settings })
    }

    /// Obtain the settled baseline. A newly created file starts with an empty
    /// baseline. Unsupported files or unavailable servers produce no observation.
    pub async fn before(&mut self, path: PathBuf) -> Option<Baseline> {
        if !self.manager.handles(&path) {
            return None;
        }
        let diagnostics =
            tokio::time::timeout(self.settings.deadline(), self.snapshot(&path, true))
                .await
                .ok()??;
        Some(Baseline { path, diagnostics })
    }

    /// Return the new diagnostics introduced by a successful edit. A successful
    /// clean edit returns an empty report so a host can clear its previous report.
    pub async fn after(&mut self, baseline: Baseline) -> Option<Report> {
        let current = tokio::time::timeout(
            self.settings.deadline(),
            self.snapshot(&baseline.path, false),
        )
        .await
        .ok()??;
        Some(difference(
            baseline.path,
            &baseline.diagnostics,
            current,
            self.settings.limit.get(),
        ))
    }

    async fn snapshot(&mut self, path: &Path, missing_is_empty: bool) -> Option<Vec<Diagnostic>> {
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let meta = match tokio::fs::metadata(path).await {
            Ok(meta) => meta,
            Err(error) if missing_is_empty && error.kind() == std::io::ErrorKind::NotFound => {
                return Some(Vec::new());
            }
            Err(_) => return None,
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let file = tokio::fs::File::open(path).await.ok()?;
        let mut text = String::new();
        file.take(MAX_BYTES + 1)
            .read_to_string(&mut text)
            .await
            .ok()?;
        if u64::try_from(text.len()).ok()? > MAX_BYTES {
            return None;
        }
        let uri = self.manager.synchronize(path, text).await.ok()?;
        let publication = self
            .manager
            .client(path)
            .await
            .ok()?
            .wait_for_diagnostics(&uri, self.settings.quiet_ms.duration())
            .await
            .ok()?;
        Some(publication.diagnostics)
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
