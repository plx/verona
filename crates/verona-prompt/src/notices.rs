//! Model-facing harness notices with stable authority, provenance and placement (#168).
//!
//! A notice is a conversation entry. Once the current invocation and all tool
//! calls in the selected history have settled, [`Notice::at_tail`] returns
//! the content for a new entry. The caller records it after the current head,
//! keeping earlier items and the epoch preamble byte-for-byte reusable.
//! During a stream or an unfinished tool round the caller keeps the notice
//! pending and checks again before preparing another invocation (spec 4.4, 4.6, 14).

//!
//! ```
//! use verona_prompt::notices::{FileChange, Notice, notice_registry};
//! use verona_content::item::{Item, Role};
//!
//! let registry = notice_registry()?;
//! let notice = Notice::FileChanged { path: "src/lib.rs".into(), change: FileChange::Modified };
//! let history = [Item::text(Role::User, "Review src/lib.rs")];
//! let ready = notice.at_tail(&registry, false, &history)?.expect("between invocations");
//! assert_eq!(ready.template.id, "notices/file_changed.md");
//! # Ok::<(), verona_prompt::template::TemplateError>(())
//! ```

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use verona_content::item::{Item, Role};
use verona_model::{entry::Retention, refs::ActorRef};

use crate::{
    registry::TemplateRegistry,
    template::{TemplateError, TemplateRef},
};

/// The model-visible authority line. It is added outside the customizable template.
pub const AUTHORITY_LABEL: &str = "Source: Verona harness";

/// The built-in notice templates, addressable by id and content digest.
pub const NOTICE_TEMPLATES: &[(&str, &str)] = &[
    (
        "notices/diagnostics.md",
        include_str!("../templates/notices/diagnostics.md"),
    ),
    (
        "notices/reminder.md",
        include_str!("../templates/notices/reminder.md"),
    ),
    (
        "notices/state_changed.md",
        include_str!("../templates/notices/state_changed.md"),
    ),
    (
        "notices/file_changed.md",
        include_str!("../templates/notices/file_changed.md"),
    ),
    (
        "notices/date_changed.md",
        include_str!("../templates/notices/date_changed.md"),
    ),
    (
        "notices/environment_changed.md",
        include_str!("../templates/notices/environment_changed.md"),
    ),
];

/// A registry containing the versioned templates for all built-in notices.
///
/// # Errors
///
/// Returns a template error if an embedded template is invalid.
pub fn notice_registry() -> Result<TemplateRegistry, TemplateError> {
    TemplateRegistry::from_embedded(NOTICE_TEMPLATES.iter().copied())
}

/// The observed change to a file. A notice reports the observation without changing the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    /// The file was added.
    Created,
    /// Its contents changed.
    Modified,
    /// The file was removed.
    Removed,
}

/// Facts supplied by the harness. Rendering reads no files, environment variables or clocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    /// Bounded observations reported by the language server after a file edit.
    Diagnostics {
        /// Display text with file, one-based location, and diagnostic severity.
        report: String,
    },
    /// A reminder of a current instruction or outstanding task.
    Reminder {
        /// The reminder text.
        text: String,
    },
    /// A session setting or state changed.
    StateChanged {
        /// The setting or state name.
        setting: String,
        /// Its old value.
        previous: String,
        /// Its current value.
        current: String,
    },
    /// A workspace file changed since the model last saw it.
    FileChanged {
        /// The observed path, preserved as supplied by the caller.
        path: String,
        /// How the file changed.
        change: FileChange,
    },
    /// The current date changed during the session.
    DateChanged {
        /// The new date as presented by the host.
        date: String,
    },
    /// A model-visible fact about the execution environment changed.
    EnvironmentChanged {
        /// The environment fact, for example `working_directory`.
        name: String,
        /// The new value.
        value: String,
    },
}

/// The content and journal metadata for a notice placed at the live head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedNotice {
    /// Authorship to record on the transition.
    pub actor: ActorRef,
    /// Session-level notices survive folds and rewinds.
    pub retention: Retention,
    /// Portable conversational content, including the harness authority label.
    pub item: Item,
    /// The template that rendered the body.
    pub template: TemplateRef,
    /// Exact versions used by includes or inheritance.
    pub dependencies: Vec<TemplateRef>,
}

impl Notice {
    /// Renders this notice for appending after `history`. The original
    /// sequence is only borrowed. Returns `None` while an invocation is in
    /// flight or earlier tool calls still await results, including siblings
    /// of a completed call. The caller can retry the same notice at the next
    /// boundary. Pass the complete selected sequence in its presentation order.
    ///
    /// # Errors
    ///
    /// Returns a template error if the selected body cannot be rendered.
    pub fn at_tail<'a>(
        &self,
        registry: &TemplateRegistry,
        invocation_active: bool,
        history: impl IntoIterator<Item = &'a Item>,
    ) -> Result<Option<RenderedNotice>, TemplateError> {
        if !ready_at_tail(invocation_active, history) {
            return Ok(None);
        }
        self.render(registry).map(Some)
    }

    /// Freeze the template and actor at receipt time. A caller can queue this
    /// result durably and append it once the current protocol group settles.
    ///
    /// # Errors
    ///
    /// Returns a template error when the notice body cannot be rendered.
    pub fn render(&self, registry: &TemplateRegistry) -> Result<RenderedNotice, TemplateError> {
        let template = match self {
            Self::Diagnostics { .. } => "notices/diagnostics.md",
            Self::Reminder { .. } => "notices/reminder.md",
            Self::StateChanged { .. } => "notices/state_changed.md",
            Self::FileChanged { .. } => "notices/file_changed.md",
            Self::DateChanged { .. } => "notices/date_changed.md",
            Self::EnvironmentChanged { .. } => "notices/environment_changed.md",
        };
        let rendered = registry.render(template, self)?;
        Ok(RenderedNotice {
            actor: ActorRef::Harness,
            retention: Retention::SESSION,
            item: Item::text(Role::User, format!("{AUTHORITY_LABEL}\n{}", rendered.text)),
            template: rendered.template,
            dependencies: rendered.dependencies,
        })
    }
}

/// Whether a queued notice can enter the selected sequence at its current head.
/// Callers holding a frozen rendered notice use the same check as [`Notice::at_tail`].
pub fn ready_at_tail<'a>(
    invocation_active: bool,
    history: impl IntoIterator<Item = &'a Item>,
) -> bool {
    if invocation_active {
        return false;
    }
    let mut pending = BTreeSet::new();
    for item in history {
        pending.extend(item.tool_calls().map(|call| call.id.as_str()));
        for result in item.tool_results() {
            pending.remove(result.call_id.as_str());
        }
    }
    pending.is_empty()
}
