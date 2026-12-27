//! One bounded presentation of a checked result, live or historical (#1592).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_context::spill::Spiller;
use verona_telemetry::init::{Redact, SecretList};
use verona_tools::result::{NativeResult, SourceCompleteness};
use verona_tools::tool::NativeMode;
use verona_tools::validate::NativeSchema;
use verona_types::resource::ResourceLabel;
use verona_types::{BaselineTokens, Blake3Digest, ByteSize};

use super::render::{CheckedTemplate, ViewFacts};
use crate::scheduler::SchedulerConfig;

pub(crate) const HISTORICAL_PREFIX: &str = "Historical result. ";

/// A caller-selected presentation of historical evidence. Both variants must
/// use the original result contract, even when the template has changed.
#[derive(Clone, Copy, Debug)]
pub enum ResultView<'a> {
    /// Display a string directly or show a bounded JSON preview.
    Direct(&'a NativeSchema),
    /// Render with a checked view.
    Template(&'a CheckedTemplate),
}

impl ResultView<'_> {
    pub(crate) fn input(&self) -> &NativeSchema {
        match self {
            Self::Direct(schema) => schema,
            Self::Template(view) => view.input(),
        }
    }
}

/// The renderer requested by the host, including its context contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedView {
    /// View export.
    pub label: ResourceLabel,
    /// Digest of the versioned rendering contract and template dependencies.
    pub revision: Blake3Digest,
}

/// How the displayed text was produced. No presentation changes the
/// underlying operation's status or the certainty of its effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewStatus {
    /// The decoded string was delivered directly.
    Text,
    /// The host supplied a JSON preview.
    Preview,
    /// The selected renderer supplied plain text.
    Rendered,
    /// The captured renderer was missing or had changed.
    Unavailable,
    /// The view failed after the operation had run.
    Failed,
    /// At least one complete record or the final text could not fit.
    OverBudget,
    /// A credential matched the presentation.
    Withheld,
}

/// Counts describe the host's bounded selection, independently of the
/// original scan and of details the template itself may choose to omit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSelection {
    /// Complete captured records supplied to the renderer.
    pub shown: usize,
    /// Remaining captured records excluded from this presentation.
    pub omitted: usize,
}

/// Durable display facts. The tool result's content keeps the actual text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativePresentation {
    /// The selected renderer, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<SelectedView>,
    /// Limit on encoded UTF-8 bytes, including host text.
    pub max_bytes: ByteSize,
    /// Independent limit in baseline tokens.
    pub max_tokens: BaselineTokens,
    /// Host window counts for values with a windows array.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<WindowSelection>,
    /// Rendering outcome.
    pub status: ViewStatus,
}

pub(crate) struct DisplayPlan<'a> {
    name: &'a str,
    spiller: &'a Spiller,
    secrets: &'a SecretList,
    historical: bool,
    selected: Option<SelectedView>,
    template: Option<&'a CheckedTemplate>,
}

impl<'a> DisplayPlan<'a> {
    pub(crate) fn live(
        mode: &'a NativeMode,
        scheduler: &'a SchedulerConfig,
        spiller: &'a Spiller,
    ) -> Self {
        let selected = mode
            .view()
            .zip(mode.view_revision())
            .map(|(label, revision)| SelectedView {
                label: label.clone(),
                revision,
            });
        let template = selected.as_ref().and_then(|target| {
            scheduler.views.get(&target.label).filter(|view| {
                view.template().label() == &target.label && view.revision() == target.revision
            })
        });
        Self {
            name: mode.qualified().as_str(),
            spiller,
            secrets: &scheduler.secrets,
            historical: false,
            selected,
            template,
        }
    }

    pub(crate) fn historical(
        name: &'a str,
        selector: ResultView<'a>,
        scheduler: &'a SchedulerConfig,
        spiller: &'a Spiller,
    ) -> Self {
        let template = match selector {
            ResultView::Direct(_) => None,
            ResultView::Template(view) => Some(view),
        };
        Self {
            name,
            spiller,
            secrets: &scheduler.secrets,
            historical: true,
            selected: template.map(|view| SelectedView {
                label: view.template().label().clone(),
                revision: view.revision(),
            }),
            template,
        }
    }

    pub(crate) fn present(
        self,
        receipt: &NativeResult,
        mut value: Value,
    ) -> (String, NativePresentation) {
        let limits = self.spiller.policy().limits_for(self.name);
        let windows = self.select(&mut value, receipt.completeness);
        let (text, status, windows) = match self.render(receipt, value, windows) {
            Ok((text, status)) => (text, status, windows),
            Err(why) => {
                // A diagnostic contains no windows, even if the renderer
                // received several. Never render a second time to make it fit.
                let none = windows.map(|selection| WindowSelection {
                    shown: 0,
                    omitted: selection.shown + selection.omitted,
                });
                let text = self.diagnostic(receipt.completeness, none, why);
                (text, why, none)
            }
        };
        (
            text,
            NativePresentation {
                view: self.selected,
                max_bytes: limits.max_bytes,
                max_tokens: limits.max_tokens,
                windows,
                status,
            },
        )
    }

    // Reserve host facts first. Charge the complete compact JSON of each
    // record, including delimiters, against both limits in a single pass.
    // The template may expand a record, so check the final bytes too.
    fn select(&self, value: &mut Value, scan: SourceCompleteness) -> Option<WindowSelection> {
        let mut items = std::mem::take(value.get_mut("windows")?.as_array_mut()?);
        let total = items.len();
        let mut sample = self.header(
            scan,
            Some(WindowSelection {
                shown: total,
                omitted: total,
            }),
        );
        sample.push_str(&value.to_string());
        let mut ends = Vec::with_capacity(total);
        for item in &items {
            if !ends.is_empty() {
                sample.push(',');
            }
            sample.push_str(&item.to_string());
            ends.push(sample.len());
        }
        let budget = self.spiller.fit_preview(self.name, &sample).len();
        let shown = ends.partition_point(|&end| end <= budget);
        items.truncate(shown);
        value["windows"] = Value::Array(items);
        Some(WindowSelection {
            shown,
            omitted: total - shown,
        })
    }

    fn render(
        &self,
        receipt: &NativeResult,
        value: Value,
        windows: Option<WindowSelection>,
    ) -> Result<(String, ViewStatus), ViewStatus> {
        if windows.is_some_and(|selection| selection.shown == 0 && selection.omitted > 0) {
            return Err(ViewStatus::OverBudget);
        }
        let (body, status) = if let Some(template) = self.template {
            if !receipt.contract.matches(template.input()) {
                return Err(ViewStatus::Unavailable);
            }
            let facts = ViewFacts {
                tool: &receipt.alias,
                mode: &receipt.mode.mode,
                shown_windows: windows.map_or(0, |s| s.shown),
                omitted_windows: windows.map(|s| s.omitted),
            };
            // Keep template diagnostics and any private data they mention
            // off the model path. Execution has already finished.
            let Ok(text) = template.render_projection(value, facts) else {
                return Err(ViewStatus::Failed);
            };
            (text, ViewStatus::Rendered)
        } else if self.selected.is_some() {
            return Err(ViewStatus::Unavailable);
        } else if let Value::String(text) = value {
            (text, ViewStatus::Text)
        } else {
            (value.to_string(), ViewStatus::Preview)
        };
        let mut text = self.header(receipt.completeness, windows);
        text.push_str(&body);
        if self.secrets.contains_bytes(text.as_bytes()) {
            return Err(ViewStatus::Withheld);
        }
        if self.spiller.fit_preview(self.name, &text).len() != text.len() {
            return Err(ViewStatus::OverBudget);
        }
        Ok((text, status))
    }

    fn header(&self, scan: SourceCompleteness, windows: Option<WindowSelection>) -> String {
        let prefix = if self.historical {
            HISTORICAL_PREFIX
        } else {
            ""
        };
        let Some(selection) = windows else {
            return prefix.to_owned();
        };
        let coverage = match scan {
            SourceCompleteness::Complete => "Scan complete.",
            SourceCompleteness::Incomplete => "Scan incomplete.",
            SourceCompleteness::Unknown => "Scan coverage unknown.",
        };
        format!(
            "{prefix}{coverage} Showing {} of {} captured windows. {} omitted.\n",
            selection.shown,
            selection.shown + selection.omitted,
            selection.omitted,
        )
    }

    fn diagnostic(
        &self,
        scan: SourceCompleteness,
        windows: Option<WindowSelection>,
        status: ViewStatus,
    ) -> String {
        let why = match status {
            ViewStatus::Unavailable => "The selected view is unavailable.",
            ViewStatus::OverBudget => "The result exceeds the display limit.",
            ViewStatus::Withheld => "Sensitive display text was withheld.",
            ViewStatus::Failed | ViewStatus::Rendered | ViewStatus::Preview | ViewStatus::Text => {
                "The view could not be rendered."
            }
        };
        let header = self.header(scan, windows);
        let text = format!("{header}{why} See the retained result for this call.");
        let safe = self.secrets.redact(&text);
        self.spiller.fit_preview(self.name, &safe).to_owned()
    }
}
