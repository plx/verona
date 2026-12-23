//! Loads the instruction files of the directories that a session reaches
//! after its start.
//!
//! Owned by #797: Nested instruction files.
//!
//! A session starts with the instruction files from the project root down to
//! its working directory, in its preamble. When one of its tools uses a path
//! below another directory, the files that apply there join the context.
//!
//! - **Trigger.** A successful call of a built-in file tool, by the canonical
//!   path that the path policy allowed ([`AgentLoop::reached_by`]). The files
//!   load before the next request is prepared.
//! - **Trust.** The files come from the checkout, like those at the start,
//!   and load under the same rules. An import stays in the project unless the
//!   host lists the file. On top of that, a file loads only if the `read` tool
//!   could read it without asking anyone ([`Access`]). Known credentials are
//!   taken out of the text, as they are out of what a tool returns.
//! - **Decision.** [`decide`] alone says whether a file that may be read is
//!   loaded.
//! - **Record.** Each load is a `snapshot.recorded` event with its
//!   [`Recorded`] object (spec 3.3), and a `capability` entry with rederivable
//!   retention (spec 11.1, 11.2). The entry's trigger is that same object.
//! - **Memory.** The live context says what is loaded, together with the
//!   record of the preamble's own load ([`record_start`]). So a resumed
//!   session loads nothing twice. An entry leaves with its scope, with a
//!   rewind and with a compaction, which can summarize it but does not keep
//!   it. The model then works without the files until a tool reaches their
//!   directory again, which loads them as they are at that time (spec 4.6).
//!
//! Every new session records its own start, a child too, so a child begins
//! with the files of the preamble and not with those that its parent reached.
//! A session from before that record was kept loads nothing later, because
//! nothing says which files it has.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use verona_exec::env::Roots;
use verona_instructions::{Candidate, FileGate, InstructionLoad, LoadError, Verdict};
use verona_model::apply::Payload;
use verona_model::capability::{self, Manual};
use verona_model::entry::{CapabilityAction, EntryBody, Retention};
use verona_model::event::SnapshotRecorded;
use verona_model::id::ObjectRef;
use verona_model::refs::ActorRef;
use verona_model::transition::{Append, load_capability};
use verona_permissions::paths::CheckedPath;
use verona_permissions::provenance::Observations;
use verona_telemetry::init::Redact as _;
use verona_tools::registry::ToolOrigin;
use verona_tools::result::ToolResult;
use verona_tools_fs::visibility::{AgentAccess, PathVisibility};
use verona_tools_patch::tool::PatchAccess;

use super::file_changes::UnaskedReads;
use super::{AgentLoop, Arc, LSP, LoopError, Pending, ToolInfo};
use crate::api::blocking;
use crate::controls::{SettingsError, read_object};
use crate::session::{EventDraft, Session, SessionError};

/// The snapshot source of the preamble's load. A later load adds `:` and the
/// directory below the project root.
const SOURCE: &str = "instructions";

/// The name that the model sees over the files of a load.
const NAME: &str = "project-instructions";

/// The object of a load. The tag tells it from what triggers other entries.
#[derive(Serialize, Deserialize)]
#[serde(tag = "verona_snapshot", rename_all = "snake_case")]
enum Recorded {
    Instructions(InstructionLoad),
}

/// Whether an object is a [`Recorded`] load, whatever else it holds.
#[derive(Deserialize)]
struct Tag {
    verona_snapshot: String,
}

/// Decides whether an instruction file that a session newly found is loaded.
///
/// This is the only place that decides, for a directly discovered file and
/// for an import. For now the answer is always yes. It will depend on
/// settings, so no caller may assume it or go around it. The loader follows
/// it before it opens the file. `file` is one that may be read.
fn decide(_file: &Candidate) -> Verdict {
    Verdict::Load
}

/// Puts what the model may read in front of [`decide`].
struct Access {
    reads: UnaskedReads,
    visibility: PathVisibility,
    roots: Roots,
}

impl Access {
    /// Why the `read` tool could not read `path` without asking. Every hop on
    /// the way to the file counts.
    fn refusal(&self, path: &Path) -> Option<String> {
        let checked = match self.reads.check(path) {
            Ok(checked) => checked,
            Err(refusal) => return Some(refusal.reason().to_owned()),
        };
        let route = checked.route().iter().map(PathBuf::as_path);
        let names = route.chain([checked.canonical()]);
        let exclusion = self.visibility.exclusion_of(&self.roots, names)?;
        let shown = path.display().to_string();
        let refusal = self
            .visibility
            .refusal(&shown, exclusion, AgentAccess::Read, false);
        Some(refusal.to_string())
    }
}

impl FileGate for Access {
    fn verdict(&self, file: &Candidate) -> Verdict {
        match self.refusal(&file.path) {
            Some(reason) => Verdict::Skip { reason },
            None => decide(file),
        }
    }
}

/// Records the load whose text the preamble of a new session holds.
pub(crate) fn record_start(
    session: &mut Session,
    load: &InstructionLoad,
) -> Result<(), SessionError> {
    let recorded = Recorded::Instructions(load.clone());
    let snapshot_ref = match session.put_json(&recorded) {
        Ok(snapshot_ref) => snapshot_ref,
        // JSON cannot hold a path that is not UTF-8, such as one below an
        // unusual home directory. The session works, and loads nothing later.
        Err(SessionError::Encode(_)) => {
            verona_log::warn!(
                "could not record the instruction files; none will load for other directories"
            );
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let event = snapshot(session, SOURCE.to_owned(), snapshot_ref);
    session.commit(event.into_iter().collect())?;
    Ok(())
}

/// The event for a snapshot, or `None` when it is the last one of its source.
fn snapshot(session: &Session, source: String, snapshot_ref: ObjectRef) -> Option<EventDraft> {
    let previous_ref = session.state().snapshots.get(&source).copied();
    (previous_ref != Some(snapshot_ref)).then(|| {
        EventDraft::new(
            session.next_id(),
            ActorRef::Harness,
            Payload::SnapshotRecorded(SnapshotRecorded {
                source,
                snapshot_ref,
                previous_ref,
            }),
        )
    })
}

/// The loads whose text the session has: its start, and each later one with an
/// entry in the live context. `None` when its start was not recorded.
fn loads_in_context(session: &Session) -> Result<Option<Vec<InstructionLoad>>, SettingsError> {
    let state = session.state();
    let Some(start) = state.snapshots.get(SOURCE) else {
        return Ok(None);
    };
    let Recorded::Instructions(start) = read_object(session, *start)?;
    let mut loads = vec![start];
    let Some(path) = state.context.head() else {
        return Ok(Some(loads));
    };
    let active = capability::active(path);
    for entry in path.entries() {
        let EntryBody::Capability { capability_ref, .. } = entry.body else {
            continue;
        };
        let Retention::Rederivable { trigger_ref } = entry.base.retention else {
            continue;
        };
        if !active.contains(&capability_ref) {
            continue;
        }
        // A host can describe the trigger of its own rules in any form.
        let trigger = session.store().get(trigger_ref.as_digest())?;
        if serde_json::from_slice(&trigger.bytes)
            .is_ok_and(|tag: Tag| tag.verona_snapshot == SOURCE)
        {
            let Recorded::Instructions(load) = read_object(session, trigger_ref)?;
            loads.push(load);
        }
    }
    Ok(Some(loads))
}

/// Logs that the workspace could not be resolved, because a call removed it
/// for example. That alone does not end the turn. The next call does.
fn warn_not_searched() {
    verona_log::warn!("could not look for instruction files in a directory reached later");
}

impl AgentLoop {
    /// The paths that a call reaches if it succeeds: `path` for a file tool
    /// that takes one, and each target of a patch in `edits`. Both are the
    /// canonical paths that the path policy allowed.
    ///
    /// A file tool is a built-in one that takes a path and runs no command. A
    /// question to a language server is not a use of the file. #766 has the
    /// tools declare this.
    pub(super) fn reached_by(
        &self,
        info: &ToolInfo,
        path: Option<&CheckedPath>,
        edits: Option<&PatchAccess>,
    ) -> Vec<PathBuf> {
        let is_file_tool = !info.path_args.is_empty()
            && info.command_arg.is_none()
            && !matches!(info.name.as_str(), LSP | crate::diagnostics::TOOL)
            && self
                .setup
                .tools
                .get(&info.name)
                .is_some_and(|tool| tool.origin() == &ToolOrigin::Builtin);
        if self.scheduler.instructions.is_none() || !is_file_tool {
            return Vec::new();
        }
        let targets = edits.into_iter().flat_map(PatchAccess::targets);
        let targets = targets.map(|(_, target)| target.as_path());
        let path = path.map(CheckedPath::canonical);
        path.into_iter()
            .chain(targets)
            .map(Path::to_path_buf)
            .collect()
    }

    /// Remembers what a call that ran reached. A process that stops before the
    /// next request forgets it, and the next call there brings it back.
    pub(super) fn note_reached(&mut self, op: &Pending<'_>, result: &ToolResult) {
        if !result.is_error {
            self.reached.extend(op.reached.iter().cloned());
        }
    }

    /// Loads the instruction files that apply to the paths reached since the
    /// last request.
    pub(crate) async fn load_reached_instructions(&mut self) -> Result<(), LoopError> {
        if self.reached.is_empty() || !crate::inputs::ready_for_notice(&self.session)? {
            return Ok(());
        }
        let reached = std::mem::take(&mut self.reached);
        let Some(loader) = self.scheduler.instructions.clone() else {
            return Ok(());
        };
        let Some(access) = self.instruction_access(&loader)? else {
            return Ok(());
        };
        let Some(mut loads) = loads_in_context(&self.session)? else {
            return Ok(());
        };
        let found = blocking::run("the instruction files", move || {
            let known = loads.len();
            for path in reached {
                loads.extend(loader.load_reached(&path, &loads, &access)?);
            }
            Ok::<_, LoadError>(loads.split_off(known))
        });
        let found = match found.await {
            Ok(Ok(found)) => found,
            Ok(Err(LoadError::Discover(_))) => {
                warn_not_searched();
                return Ok(());
            }
            // The runtime is shutting down, so no request follows.
            Err(_) => return Ok(()),
        };
        for load in found {
            self.record_reached(load)?;
        }
        Ok(())
    }

    /// What the model may read now. `None` without files on this host.
    fn instruction_access(
        &self,
        loader: &verona_instructions::InstructionLoader,
    ) -> Result<Option<Access>, LoopError> {
        let Some(env) = self.shared_environment().filter(|env| env.has_host_files()) else {
            return Ok(None);
        };
        let mut paths = match self.tool_paths() {
            Ok(Some(paths)) => paths,
            Ok(None) => return Ok(None),
            Err(_) => {
                warn_not_searched();
                return Ok(None);
            }
        };
        for file in loader.external_files() {
            paths = Arc::new(Arc::unwrap_or_clone(paths).admit_reads(file));
        }
        Ok(Some(Access {
            // The result of the call that led here is in the context by now.
            reads: UnaskedReads::new(self, env, paths, Observations::Present)?,
            visibility: self.scheduler.visibility.clone(),
            roots: env.roots().clone(),
        }))
    }

    /// Commits a later load: its snapshot, and the entry that shows its text.
    fn record_reached(&mut self, mut load: InstructionLoad) -> Result<(), LoopError> {
        // What `read` returns goes through `redact::result`. This text does not,
        // so take out the known credentials here.
        if let Cow::Owned(clean) = self.scheduler.secrets.redact(&load.snapshot.text) {
            load.snapshot.text = clean;
            load.snapshot.digest = load.snapshot.compute_digest();
        }
        let session = &self.session;
        let below = load
            .directory
            .strip_prefix(&load.root)
            .unwrap_or(&load.directory);
        let place = if below.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            below.display().to_string()
        };
        let files = &load.snapshot;
        let skipped = files.skipped.len();
        let cut = files.files.iter().filter(|file| file.truncated).count();
        let manual = (!files.text.is_empty()).then(|| Manual {
            name: NAME.to_owned(),
            description: "Project instructions for a directory that the work has reached.".into(),
            body: format!(
                "These project instructions apply to work in `{place}`:\n\n{}",
                files.text
            ),
        });
        let snapshot_ref = session.put_json(&Recorded::Instructions(load))?;
        let event = snapshot(session, format!("{SOURCE}:{place}"), snapshot_ref);
        if event.is_some() && skipped + cut > 0 {
            verona_log::warn!(
                "skipped or cut an instruction file for a directory reached later";
                skipped,
                cut
            );
        }
        let cause = event.as_ref().map(|event| session.event_ref(event.id));
        let mut drafts = Vec::from_iter(event);
        if let Some(manual) = manual {
            let capability_ref = session.put_json(&manual)?;
            let at = session.event_ref(session.next_id());
            let entry = capability::entry(
                session.next_id(),
                capability_ref,
                CapabilityAction::Add,
                Retention::Rederivable {
                    trigger_ref: snapshot_ref,
                },
            );
            let change = load_capability(
                session.state(),
                Append {
                    expected_head: session.state().head_revision_id,
                    revision_id: session.next_id(),
                    added: vec![entry],
                    defined_by: at,
                },
            )?;
            let mut draft = EventDraft::new(
                at.event_id,
                ActorRef::Harness,
                Payload::ContextTransitionCommitted(Box::new(change)),
            );
            draft.caused_by.extend(cause);
            drafts.push(draft);
        }
        self.session.commit(drafts)?;
        Ok(())
    }
}
