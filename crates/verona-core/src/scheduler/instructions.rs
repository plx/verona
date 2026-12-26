//! Loads the instruction files of a session: those that it starts with, and
//! those of the directories that it reaches later.
//!
//! Owned by #797: Nested instruction files. The check on what may load is from
//! #1385.
//!
//! A session starts with the instruction files from the project root down to
//! its working directory, in its preamble
//! ([`SchedulerConfig::load_instructions`]). When one of its tools uses a path
//! below another directory, the files that apply there join the context.
//!
//! # What may load
//!
//! [`Access`] decides, for both loads. The files come from the checkout, which
//! nobody has to trust first, so one of them can be a link to any file on the
//! disk or import one. The text goes to the provider without a question.
//!
//! - A file from the checkout, and each file that it imports, loads only if
//!   the `read` tool could read it without asking anyone ([`UnaskedReads`],
//!   and the ignore files). Each hop of a link counts. Trust in the workspace
//!   makes no difference.
//! - At the start the whole project counts as readable, because a session in a
//!   subdirectory follows the files above it too. The rules and the ignore
//!   files of the project hold there. Later only the working directory does.
//!   Otherwise the model could write an instruction file that imports what
//!   `read` refuses to show it.
//! - A file that the host names loads whatever `read` may do: the user's own
//!   files with their imports, and the files in `external_imports`. Each can be
//!   a link, as long as the checkout has no say in where it leads. A file of
//!   the user counts as one of the checkout from the first name on the way that
//!   lies in the project. So nothing in a checkout passes for the user's when
//!   the project is the home directory, for example. An entry of
//!   `external_imports` that leads through a link in the project allows
//!   nothing. It is reported as skipped, as one that cannot be resolved is.
//! - Known credentials are taken out of the text, as they are out of what a
//!   tool returns, before the size cap can cut one in two.
//!
//! # Later loads
//!
//! - **Trigger.** A successful call of a built-in file tool, by the canonical
//!   path that the path policy allowed ([`AgentLoop::reached_by`]). The files
//!   load before the next request is prepared.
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
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use verona_config::canonical::CanonicalPath;
use verona_exec::env::{EnvError, Roots};
use verona_instructions::{
    Candidate, FileGate, InstructionLoad, InstructionLoader, InstructionScope, LoadError, Verdict,
};
use verona_model::apply::Payload;
use verona_model::capability::{self, Manual};
use verona_model::entry::{CapabilityAction, EntryBody, Retention};
use verona_model::event::SnapshotRecorded;
use verona_model::id::ObjectRef;
use verona_model::refs::ActorRef;
use verona_model::transition::{Append, load_capability};
use verona_permissions::matcher::MatcherError;
use verona_permissions::paths::{
    CheckedPath, PathPolicyError, PathViolation, first_inside, resolve,
};
use verona_permissions::provenance::Observations;
use verona_permissions::rule::RuleSet;
use verona_telemetry::init::{Redact as _, SecretList};
use verona_tools::registry::ToolOrigin;
use verona_tools::result::ToolResult;
use verona_tools_fs::visibility::PathVisibility;
use verona_tools_patch::tool::PatchAccess;
use verona_types::{AbsolutePath, BuiltinTool, ConfigRoot};

use super::reads::{NotUnasked, UnaskedReads};
use super::{AgentLoop, Arc, LoopError, Pending, ScheduleError, SchedulerConfig, ToolInfo};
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

/// Why the instruction files of a session could not be looked for.
#[derive(Debug, thiserror::Error)]
pub enum InstructionError {
    /// The working directory could not be resolved, or the project root could
    /// not be found.
    #[error(transparent)]
    Load(#[from] LoadError),
    /// A permission rule could not be compiled.
    #[error(transparent)]
    Rules(#[from] MatcherError),
    /// An execution root could not be protected.
    #[error(transparent)]
    Paths(#[from] PathPolicyError),
    /// The project root is not one that the model can have.
    #[error(transparent)]
    Root(#[from] EnvError),
}

impl SchedulerConfig {
    /// Loads the instruction files that a new session starts with, for
    /// [`RequestPreamble::set_instructions`](crate::prepare::RequestPreamble::set_instructions).
    /// It needs no session, so a host can also ask it which files one would
    /// get.
    ///
    /// A file from the checkout, and each file that it imports, loads only if
    /// the `read` tool could read it without asking anyone. The whole project
    /// counts as readable for this. The user's own files and those that the
    /// loader's settings list load in any case, unless the way to one leads
    /// through the project. A file that is left out is among the skipped ones,
    /// with the reason. The known credentials in [`secrets`](Self::secrets) are
    /// taken out of the text.
    ///
    /// `roots` are those of the environment that the session gets.
    ///
    /// # Errors
    ///
    /// Returns an error if a directory cannot be resolved, the search for the
    /// project root fails, or a permission rule cannot be compiled.
    pub fn load_instructions(
        &self,
        loader: &InstructionLoader,
        roots: &Roots,
    ) -> Result<InstructionLoad, InstructionError> {
        let access = Access::new(self, &self.rules, loader, roots, When::Start)?;
        Ok(loader.load_at_start(&access)?)
    }

    /// The [read check](verona_config::boundary::DiscoveryGate) for skills,
    /// commands and agent profiles (#1392). A file in the checkout, or one
    /// reached through a link there, must pass the same checks as an
    /// instruction file at startup. `external_imports` only applies to
    /// instructions. The check does file I/O.
    ///
    /// # Errors
    ///
    /// Returns an error if the path policy or permission rules cannot be
    /// prepared. The check itself returns a reason for the host to report.
    pub fn discovery_gate(
        &self,
        project: &ConfigRoot,
        roots: &Roots,
    ) -> Result<impl Fn(&Path, &CanonicalPath) -> io::Result<()> + use<>, InstructionError> {
        let access = Access::for_project(
            self,
            &self.rules,
            project.as_path().to_owned(),
            roots,
            When::Start,
        )?;
        Ok(move |path: &Path, target: &CanonicalPath| access.discovered(path, target))
    }
}

/// When a load happens, which says how far it may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// Before the first request, with no result of a tool in the context.
    Start,
    /// After a call has reached a directory. Its result is in the context.
    Reached,
}

/// What a session may load. The [module docs](self) state the rule.
struct Access {
    reads: UnaskedReads,
    visibility: PathVisibility,
    /// The directories whose ignore files count.
    roots: Roots,
    /// The resolved project root.
    project: PathBuf,
    /// The files that the host lists, by their resolved paths, there or not. An
    /// entry that leads through a link in the project is not among them
    /// ([`listed_file`]).
    listed: Vec<PathBuf>,
    when: When,
    /// The known credentials, which the text goes without.
    secrets: Arc<SecretList>,
}

impl Access {
    fn new(
        config: &SchedulerConfig,
        rules: &RuleSet,
        loader: &InstructionLoader,
        roots: &Roots,
        when: When,
    ) -> Result<Self, InstructionError> {
        let project = loader.plan()?.root;
        let mut access = Self::for_project(config, rules, project, roots, when)?;
        // The loader asks for the verdict on each entry, and reports why one
        // allows nothing.
        access.listed = loader
            .external_imports()
            .filter_map(|entry| listed_file(&entry, &access.project).ok())
            .collect();
        Ok(access)
    }

    fn for_project(
        config: &SchedulerConfig,
        rules: &RuleSet,
        project: PathBuf,
        roots: &Roots,
        when: When,
    ) -> Result<Self, InstructionError> {
        let mut roots = roots.clone();
        let mut paths = Arc::unwrap_or_clone(config.path_policy(&roots)?);
        let (also, observations) = match when {
            When::Start => {
                roots = roots.with_additional(&project)?;
                paths = paths.admit_reads(project.clone());
                (Some(project.as_path()), Observations::Absent)
            }
            When::Reached => (None, Observations::Present),
        };
        let home = config.home.as_deref();
        let reads = UnaskedReads::new(rules, home, Arc::new(paths), also, observations)?;
        Ok(Self {
            reads,
            visibility: config.visibility.clone(),
            roots,
            project,
            listed: Vec::new(),
            when,
            secrets: Arc::clone(&config.secrets),
        })
    }

    /// The name by which the checkout answers for `file`, or `None` for a file
    /// that the host names.
    fn name_in_checkout(&self, file: &Candidate) -> Result<Option<PathBuf>, PathViolation> {
        let (end, _) = resolve(&file.path)?;
        if self.listed.contains(&end) {
            return Ok(None);
        }
        let importer = file.importer.as_deref();
        match file.scope {
            InstructionScope::Project => Ok(Some(file.path.clone())),
            InstructionScope::User => Ok(first_inside(&file.path, &self.project)?.or_else(|| {
                let named_there = importer.is_some_and(|by| by.starts_with(&self.project));
                named_there.then(|| file.path.clone())
            })),
        }
    }

    /// The path that `read` could read without asking. Every hop on the way
    /// to the file counts.
    fn check(&self, path: &Path) -> Result<CheckedPath, NotUnasked> {
        let checked = self.reads.check(path)?;
        let route = checked.route().iter().map(PathBuf::as_path);
        let names = route.chain([checked.canonical()]);
        let shown = path.display().to_string();
        if let Some(reason) = self
            .visibility
            .reason_for_person(&self.roots, names, &shown)
        {
            return Err(NotUnasked::Hidden(reason));
        }
        Ok(checked)
    }

    /// Checks a skill, command or agent file before discovery opens it. The
    /// path and the resolved file must still agree after checking access.
    fn discovered(&self, path: &Path, target: &CanonicalPath) -> io::Result<()> {
        use io::ErrorKind::PermissionDenied;
        let changed = || io::Error::new(PermissionDenied, "the source changed during discovery");
        let name = if path.starts_with(&self.project) {
            path.to_owned()
        } else if let Some(name) = first_inside(path, &self.project).map_err(io::Error::other)? {
            name
        } else if target.as_path().starts_with(&self.project) {
            return Err(changed());
        } else {
            // A personal file with no link in the checkout.
            return Ok(());
        };
        let checked = self.check(&name).map_err(|refusal| match refusal {
            NotUnasked::Path(error) => io::Error::new(PermissionDenied, error),
            NotUnasked::Rules(refusal) => {
                io::Error::new(PermissionDenied, refusal.reason().to_owned())
            }
            NotUnasked::Hidden(reason) => io::Error::new(PermissionDenied, reason),
        })?;
        if !checked.exists() || checked.canonical() != target.as_path() {
            return Err(changed());
        }
        Ok(())
    }

    /// Why a session skips an instruction file, for `verona doctor`.
    fn refusal(&self, path: &Path) -> Option<String> {
        match self.check(path) {
            Ok(_) => None,
            Err(NotUnasked::Path(PathViolation::OutsideWorkspace { path: outside })) => {
                Some(self.outside(path, &outside))
            }
            Err(refusal) => Some(refusal.reason()),
        }
    }

    /// Says that `outside`, where `path` leads or a link on the way there, is
    /// out of reach, and what the host can do about it. Both loads say the same
    /// about a file outside the project, so that a later one does not report it
    /// again.
    fn outside(&self, path: &Path, outside: &Path) -> String {
        let place = if outside.starts_with(&self.project) {
            "working directory"
        } else {
            "project"
        };
        let is_the_end = resolve(path).is_ok_and(|(end, _)| end == outside);
        let outside = outside.display();
        if is_the_end {
            format!(
                "{outside} is outside the {place}: list it in `external_imports`, in your own \
                 [instructions] settings, to allow it"
            )
        } else {
            format!("the way there leads through {outside}, which is outside the {place}")
        }
    }
}

impl FileGate for Access {
    fn verdict(&self, file: &Candidate) -> Verdict {
        let refusal = match self.name_in_checkout(file) {
            Ok(None) => None,
            Ok(Some(name)) => self.refusal(&name),
            Err(violation) => Some(NotUnasked::Path(violation).reason()),
        };
        match (refusal, self.when) {
            (Some(reason), _) => Verdict::Skip { reason },
            (None, When::Start) => Verdict::Load,
            (None, When::Reached) => decide(file),
        }
    }

    fn entry_verdict(&self, entry: &AbsolutePath) -> Verdict {
        match listed_file(entry, &self.project) {
            Ok(_) => Verdict::Load,
            Err(reason) => Verdict::Skip { reason },
        }
    }

    /// Takes out the known credentials. What `read` returns goes through
    /// `redact::result`, and this text does not.
    fn clean<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.secrets.redact(text)
    }
}

/// The resolved path that `entry`, one of the `external_imports` of the host,
/// names, whether or not a file is there. Otherwise why it names none, for a
/// person to read.
///
/// An entry whose way leads through a link in the project names nothing,
/// because the checkout can point that link at any file.
fn listed_file(entry: &AbsolutePath, project: &Path) -> Result<PathBuf, String> {
    let entry = entry.as_path();
    let way = resolve(entry).and_then(|(file, _)| Ok((file, first_inside(entry, project)?)));
    let (file, entered) = way.map_err(|violation| {
        let reason = NotUnasked::Path(violation).reason();
        format!("the way there cannot be followed: {reason}")
    })?;
    match entered {
        Some(name) if name != file => Err(format!(
            "`{}` is in the project and leads on through a symbolic link, which the project can \
             point at any file. List the file by a path that uses no link in the project.",
            name.display()
        )),
        _ => Ok(file),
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
            && !matches!(
                BuiltinTool::from_name(&info.name),
                Some(BuiltinTool::Lsp | BuiltinTool::LspDiagnostics)
            )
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

    /// What the session may load now. `None` without files on this host.
    fn instruction_access(&self, loader: &InstructionLoader) -> Result<Option<Access>, LoopError> {
        let Some(env) = self.shared_environment().filter(|env| env.has_host_files()) else {
            return Ok(None);
        };
        let rules = self.tool_rules()?;
        match Access::new(&self.scheduler, &rules, loader, env.roots(), When::Reached) {
            Ok(access) => Ok(Some(access)),
            Err(InstructionError::Rules(error)) => Err(ScheduleError::from(error).into()),
            Err(
                InstructionError::Load(_) | InstructionError::Paths(_) | InstructionError::Root(_),
            ) => {
                warn_not_searched();
                Ok(None)
            }
        }
    }

    /// Commits a later load: its snapshot, and the entry that shows its text.
    fn record_reached(&mut self, load: InstructionLoad) -> Result<(), LoopError> {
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
