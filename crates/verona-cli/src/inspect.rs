//! Read-only inspection of frozen invocations, context revisions and the
//! scope/attempt tree. Owned by #114 (spec 3.5, 13.1 and 16.2).

mod cache;
mod decisions;
mod diff;
pub(crate) mod labels;
pub(crate) mod settings;
mod transitions;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use verona_config::{
    paths::{ProjectDataPaths, StorageLayout},
    personal::ProjectIdentity,
};
use verona_content::item::{Item, Role};
use verona_core::api::{ApiError, PreviewError, ScopeTextOrigins, SessionReader, entry_costs};
use verona_core::prepare::{
    FrozenModelConfig, ModelConfig, PrepareError, RequestCosts, last_conversation_input,
};
use verona_core::session::track_epoch;
use verona_model::{
    apply::AnyEvent,
    entry::{ContextEntry, EntryBody},
    epoch::Epoch,
    id::{AttemptId, EntryId, InvocationId, ObjectRef, ProjectionId, RevisionId, SessionId},
    invocation::{InvocationInput, InvocationRecord},
    outcome::Outcome,
    scope::ScopeAttempt,
    state::SessionState,
};
use verona_provider::adapter::SourceMap;
use verona_store::{
    layout::{objects_dir, session_file},
    objects::{FsObjectStore, Object},
    projections::{ProjectionError, Projections, open_if_created, session_events},
    schema::StoreOptions,
};
use verona_tokens::estimator::{EstimatorRegistry, TokenEstimator};
use verona_types::{BaselineTokens, MediaType, error::ErrorChain, escape::Escaped};

use crate::output::{Output, write_json};

/// Arguments shared by the inspector's views.
#[derive(Debug, Args)]
pub(crate) struct InspectArgs {
    /// Select this session. Context, scopes, decisions, settings and transitions default to the most recently used session.
    #[arg(long, global = true, value_name = "ID")]
    session: Option<SessionId>,

    /// Resolve the project from this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Print a JSON object.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    view: View,
}

#[derive(Debug, Subcommand)]
enum View {
    /// Export private approval samples and the offline report. Requires --session and --json.
    ApprovalShadow,
    /// Show the current Git branch, commit and working tree changes.
    Git,
    /// Show the exact frozen provider request and where its parts came from.
    Invocation { id: InvocationId },
    /// Show entries and estimated token costs on the selected context path.
    Context {
        /// Inspect this committed revision instead of the current head.
        #[arg(long, value_name = "ID")]
        revision: Option<RevisionId>,
    },
    /// Compare Messages cache expectations and reported token counts in session order.
    Cache,
    /// Show the scope attempt tree and recorded outcomes.
    Scopes,
    /// Show lifecycle proposals, verdicts, signals and resolutions.
    Decisions {
        /// Include events through this sequence number. Defaults to the current head.
        #[arg(long, value_name = "SEQ")]
        through: Option<verona_model::id::Seq>,
    },
    /// Show the recorded role, model overrides, permissions and configuration layers.
    Settings {
        /// Include events through this sequence number. Defaults to the current head.
        #[arg(long, value_name = "SEQ")]
        through: Option<verona_model::id::Seq>,
    },
    /// List committed context changes, their revision links and estimated costs.
    Transitions,
    /// Compare two recorded context revisions or frozen invocation inputs.
    #[command(subcommand)]
    Diff(diff::Target),
}

pub(crate) fn run(args: &InspectArgs, out: &mut Output<impl Write>) -> Result<()> {
    if matches!(args.view, View::ApprovalShadow) {
        ensure!(
            args.session.is_some() && args.json,
            "private approval samples require --session and --json"
        );
    }
    let cwd = args.cwd.as_deref().unwrap_or(Path::new("."));
    if matches!(args.view, View::Git) {
        ensure!(
            args.session.is_none(),
            "inspect git takes a checkout directory and no session ID"
        );
        let git = verona_checkpoint::git::inspect(cwd)?.with_context(|| {
            format!(
                "the directory {} is not in a Git working tree",
                cwd.display()
            )
        })?;
        if args.json {
            return write_json(out, &git);
        }
        writeln!(
            out,
            "Branch  {}",
            Escaped::line(git.branch.as_deref().unwrap_or("(detached HEAD)"))
        )?;
        writeln!(
            out,
            "Commit  {}",
            git.commit
                .map_or_else(|| "(unborn)".to_owned(), |id| id.to_string())
        )?;
        writeln!(out, "{git}")?;
        return Ok(());
    }
    let project = StorageLayout::from_env()?.project_data(&ProjectIdentity::resolve(cwd)?)?;
    inspect(&project, args, out)
}

fn inspect(
    project: &ProjectDataPaths,
    args: &InspectArgs,
    out: &mut Output<impl Write>,
) -> Result<()> {
    let sessions = if let Some(id) = args.session {
        vec![id]
    } else {
        let found = crate::sessions::find_current(project)?;
        // A search by invocation ID needs no newest session, so it can pass
        // over one that cannot be read.
        if matches!(
            args.view,
            View::Invocation { .. } | View::Diff(diff::Target::Invocations { .. })
        ) {
            found.search_order()
        } else {
            let rows = found
                .newest_first()
                .context("finding the most recently used session; use --session to choose one")?;
            rows.into_iter().map(|r| r.session_id).collect()
        }
    };
    let first = sessions
        .first()
        .context("this project has no recorded sessions")?;
    match args.view {
        #[expect(
            clippy::unreachable,
            reason = "`run`, the only caller, returns for `Git` before it looks for a session"
        )]
        View::Git => unreachable!("live Git inspection runs before opening a session"),
        View::ApprovalShadow => {
            use verona_core::{decisions::shadow, session::Session};
            let session = read_only_env(project, *first)
                .and_then(|env| Ok(Session::open(env, *first)?))
                .with_context(|| reading(project, *first))?;
            write_json(out, &shadow::export(&session)?)
        }
        View::Invocation { id } => {
            let (session, record) = lookup_invocation(project, &sessions, id)?;
            show_invocation(out, args.json, session, &record, project)
        }
        View::Context { revision } => {
            let history = scope_history(project, *first, revision)?;
            show_context(out, args.json, *first, &history, project)
        }
        View::Diff(target) => diff::show(out, args.json, target, project, &sessions),
        View::Cache => cache::show(out, args.json, project, *first),
        View::Decisions { through } => decisions::show(out, args.json, project, *first, through),
        View::Settings { through } => settings::show(out, args.json, project, *first, through),
        View::Transitions => transitions::show(out, args.json, project, *first),
        View::Scopes => {
            let History { state, origins, .. } = scope_history(project, *first, None)?;
            show_scopes(out, args.json, *first, &state, &origins, project)
        }
    }
}

/// The step that an error in reading a session belongs to.
pub(crate) fn reading(project: &ProjectDataPaths, session: SessionId) -> String {
    let file = project.dir().join(session_file(&session));
    format!("reading session {session} from {}", file.display())
}

fn session_path(project: &ProjectDataPaths, session: SessionId) -> Result<PathBuf> {
    let path = project.dir().join(session_file(&session));
    ensure!(path.try_exists()?, "this project has no such session");
    Ok(path)
}

pub(crate) fn session_reader(
    project: &ProjectDataPaths,
    session: SessionId,
) -> Result<SessionReader> {
    read_only_env(project, session)
        .and_then(|env| Ok(SessionReader::open(&env, session)?))
        .with_context(|| reading(project, session))
}

fn read_only_env(
    project: &ProjectDataPaths,
    session: SessionId,
) -> Result<verona_core::session::SessionEnv> {
    use std::sync::Arc;
    use verona_store::journal::SqliteJournal;
    let path = session_path(project, session)?;
    let journal = SqliteJournal::open_if_created(&path, &StoreOptions::default())?
        .ok_or(ApiError::Missing(session))?;
    Ok(verona_core::session::SessionEnv::new(
        Arc::new(journal),
        Arc::new(FsObjectStore::existing(objects_dir(project.dir()))),
    ))
}

fn lookup_invocation(
    project: &ProjectDataPaths,
    sessions: &[SessionId],
    id: InvocationId,
) -> Result<(SessionId, InvocationRecord)> {
    let mut unreadable = None;
    for &session in sessions {
        let found = find_invocation(project, session, id);
        match found.with_context(|| reading(project, session)) {
            Ok(Some(record)) => return Ok((session, record)),
            Ok(None) => {}
            Err(error) => {
                unreadable.get_or_insert(error);
            }
        }
    }
    if let Some(error) = unreadable {
        return Err(error.context(format!("could not finish searching for invocation {id}")));
    }
    bail!("invocation {id} was not found in the selected sessions")
}

fn find_invocation(
    project: &ProjectDataPaths,
    session: SessionId,
    id: InvocationId,
) -> Result<Option<InvocationRecord>> {
    let mut conn = open_if_created(&session_path(project, session)?, &StoreOptions::default())?
        .ok_or(ApiError::Missing(session))?;
    let tx = conn.transaction()?;
    // Engine journals from before projected appends, and a lagging
    // projection, are still inspectable.
    match Projections::new(&tx) {
        Ok(rows) if rows.is_current(&session)? => Ok(rows.invocation(&session, id)?),
        Ok(_) | Err(ProjectionError::Version { .. }) => {
            let events = recorded(session, session_events(&tx, &session)?)?;
            Ok(SessionState::replay(&events)?.invocations.get(id).cloned())
        }
        Err(other) => Err(other.into()),
    }
}

/// Fails if a killed process never finished creating the session. Its file
/// then holds no events, or not even tables.
fn recorded(id: SessionId, events: Vec<AnyEvent>) -> Result<Vec<AnyEvent>> {
    ensure!(!events.is_empty(), ApiError::Missing(id));
    Ok(events)
}

fn read_events(project: &ProjectDataPaths, id: SessionId) -> Result<Vec<AnyEvent>> {
    let read = || {
        let conn = open_if_created(&session_path(project, id)?, &StoreOptions::default())?
            .ok_or(ApiError::Missing(id))?;
        recorded(id, session_events(&conn, &id)?)
    };
    read().with_context(|| reading(project, id))
}

// The SQL projections store revision heads and closures. The entries and
// authored outcomes themselves are in the journal. Stop at a named revision
// so an epoch change cannot discard its historical entry tree.
pub(super) fn state_at(
    project: &ProjectDataPaths,
    id: SessionId,
    revision: Option<RevisionId>,
) -> Result<SessionState> {
    replay_through(project, id, revision, |_, _| {})
}

/// A replayed state, and what its events record beyond it.
struct History {
    state: SessionState,
    origins: ScopeTextOrigins,
    epoch: Option<Epoch>,
}

fn scope_history(
    project: &ProjectDataPaths,
    id: SessionId,
    revision: Option<RevisionId>,
) -> Result<History> {
    let mut origins = ScopeTextOrigins::default();
    let mut epoch = None;
    let state = replay_through(project, id, revision, |state, event| {
        origins.observe(state, event);
        track_epoch(&mut epoch, event);
    })?;
    Ok(History {
        state,
        origins,
        epoch,
    })
}

fn replay_through(
    project: &ProjectDataPaths,
    id: SessionId,
    revision: Option<RevisionId>,
    mut inspect: impl FnMut(&SessionState, &AnyEvent),
) -> Result<SessionState> {
    let events = read_events(project, id)?;
    let mut state = SessionState::default();
    for event in &events {
        state.apply(event).with_context(|| reading(project, id))?;
        inspect(&state, event);
        if revision.is_some() && state.head_revision_id == revision {
            return Ok(state);
        }
    }
    if let Some(id) = revision {
        bail!("unknown context revision {id}");
    }
    Ok(state)
}

fn object(project: &ProjectDataPaths, reference: ObjectRef) -> Result<Object> {
    FsObjectStore::read_existing(&objects_dir(project.dir()), reference.as_digest())
        .with_context(|| format!("reading object {reference}"))
}

// Scope tools and repair checks store JSON strings for goals and narratives
// and a canonical user Item for a projection. Other writers can use plain text.
// Preserve the stored form for JSON inspection (#632).
struct ScopeText {
    raw: String,
    media_type: MediaType,
}

impl ScopeText {
    fn read(project: &ProjectDataPaths, reference: ObjectRef) -> Result<Self> {
        let object = object(project, reference)?;
        Ok(Self {
            raw: String::from_utf8(object.bytes)
                .with_context(|| format!("decoding text object {reference}"))?,
            media_type: object.meta.media_type,
        })
    }

    fn render(self, json_output: bool, json_writer: impl FnOnce() -> bool) -> String {
        if json_output {
            return self.raw;
        }
        let text = if self.media_type == MediaType::JSON || json_writer() {
            decoded_scope_text(&self.raw).unwrap_or(self.raw)
        } else {
            self.raw
        };
        // Keep each scope tree row on one line, including untrusted text.
        Escaped::line(text).to_string()
    }
}

pub(crate) fn decoded_scope_text(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    if let Value::String(text) = value {
        return Some(text);
    }
    // Unwrap only a pure text projection. Keep unknown fields, citations
    // and non-text blocks visible in the original representation.
    let blocks = value.get("content")?.as_array()?;
    if value.as_object()?.len() != 2 || value.get("role")? != "user" || blocks.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.as_object()?.len() != 2 || block.get("type")? != "text" {
            return None;
        }
        parts.push(block.get("text")?.as_str()?);
    }
    Some(parts.join("\n"))
}

fn encoded_body(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({"encoding":"utf-8", "body":text}),
        Err(_) => json!({"encoding":"bytes", "body":bytes}),
    }
}

fn show_invocation(
    out: &mut Output<impl Write>,
    json_output: bool,
    session: SessionId,
    record: &InvocationRecord,
    project: &ProjectDataPaths,
) -> Result<()> {
    let request = object(project, record.input.request_ref)?;
    let mappings: Option<SourceMap> = record
        .input
        .source_map_ref
        .map(|r| -> Result<_> { Ok(serde_json::from_slice(&object(project, r)?.bytes)?) })
        .transpose()?;
    let reconciliation = record
        .transport_attempts
        .last()
        .map(|reference| -> Result<_> {
            let bytes = object(project, *reference)?.bytes;
            Ok(verona_core::retry::TransportAttempt::reconciliation_from(
                &bytes,
            ))
        })
        .transpose()?
        .flatten();
    let mut sources = BTreeMap::<&str, Vec<&str>>::new();
    if let Some(map) = &mappings {
        for mapping in map.mappings() {
            sources
                .entry(mapping.source.as_str())
                .or_default()
                .push(&mapping.pointer);
        }
    }
    if json_output {
        // Preserve whitespace, duplicate keys, number spelling, and all
        // bytes, even when a provider's body is not UTF-8.
        return write_json(
            out,
            &json!({
                "session_id": session,
                "invocation": record,
                "input_reconciliation": reconciliation,
                "request": encoded_body(&request.bytes),
                "source_map": mappings.as_ref().map(|_| &sources)
            }),
        );
    }
    writeln!(
        out,
        "Invocation {} ({})",
        record.input.invocation_id,
        labels::dispatch(record.status)
    )?;
    writeln!(
        out,
        "Request {} ({} bytes)",
        record.input.request_ref,
        request.bytes.len()
    )?;
    if let Some(check) = reconciliation {
        writeln!(
            out,
            "Input tokens: estimated {}, reported {}, absolute error {} (margin {}, {})",
            check.prediction.estimated,
            check.reported,
            check.absolute_error,
            check.margin,
            if check.outside_margin {
                "outside margin"
            } else {
                "within margin"
            }
        )?;
    }
    out.write_original(&request.bytes)?;
    if mappings.is_some() {
        writeln!(out, "Source map ({} sources)", sources.len())?;
        for (source, locations) in sources {
            let row = format!("{source}  {}", locations.join(", "));
            writeln!(out, "  {}", Escaped::line(row))?;
        }
    } else {
        writeln!(out, "No source map recorded")?;
    }
    Ok(())
}

#[derive(Serialize)]
struct ContextRow<'a> {
    entry: &'a ContextEntry,
    estimated_tokens: u64,
    content: Option<Value>,
}

/// One row of the context view. `costs` holds what preparation counts for
/// each entry. Without it, the row counts the stored content as one message.
fn context_row<'a>(
    entry: &'a ContextEntry,
    history: &History,
    costs: Option<&BTreeMap<EntryId, BaselineTokens>>,
    project: &ProjectDataPaths,
    estimator: &dyn TokenEstimator,
    json_output: bool,
) -> Result<ContextRow<'a>> {
    let (stored, content) = match &entry.body {
        EntryBody::Content { content_ref, .. } => {
            let item: Item = serde_json::from_slice(&object(project, *content_ref)?.bytes)
                .with_context(|| format!("decoding content of entry {}", entry.id()))?;
            let content = serde_json::to_value(&item)?;
            (Some(item), Some(content))
        }
        EntryBody::ScopeResult {
            outcome_id,
            projection_id,
            ..
        } => {
            let outcome = history
                .state
                .context
                .outcome(*outcome_id)
                .with_context(|| format!("missing outcome {outcome_id}"))?;
            let projection = outcome
                .projections
                .iter()
                .find(|p| p.id == *projection_id)
                .with_context(|| format!("missing outcome projection {projection_id}"))?;
            match projection.content_ref {
                Some(r) => {
                    let text = ScopeText::read(project, r)?;
                    (
                        Some(Item::text(Role::User, text.raw.clone())),
                        Some(Value::String(text.render(json_output, || {
                            history.origins.projection(outcome, projection)
                        }))),
                    )
                }
                None => (None, None),
            }
        }
        EntryBody::Capability {
            action,
            capability_ref,
        } => {
            let item = verona_core::capabilities::decode_document(
                &object(project, *capability_ref)?.bytes,
                entry.id(),
                *action,
            )
            .with_context(|| format!("decoding capability of entry {}", entry.id()))?
            .item;
            let content = serde_json::to_value(&item)?;
            (Some(item), Some(content))
        }
        EntryBody::ScopeOpen { .. } | EntryBody::ScopeSuccession { .. } => (None, None),
    };
    let cost = match costs {
        Some(costs) => costs.get(&entry.id()).copied(),
        None => stored.map(|item| RequestCosts::item_tokens(&item, estimator)),
    };
    Ok(ContextRow {
        entry,
        estimated_tokens: cost.unwrap_or_default().get(),
        content,
    })
}

/// The live epoch's last request of the conversation that a model received,
/// and its settings.
fn last_received<'a>(
    state: &'a SessionState,
    project: &ProjectDataPaths,
) -> Result<Option<(&'a InvocationInput, ModelConfig)>> {
    state
        .epoch_id
        .and_then(|epoch| last_conversation_input(state, epoch))
        .map(|input| {
            let settings = object(project, input.model_config_ref)?;
            let frozen: FrozenModelConfig = serde_json::from_slice(&settings.bytes)
                .with_context(|| format!("decoding model settings of {}", input.invocation_id))?;
            Ok((input, frozen.config))
        })
        .transpose()
}

fn show_context(
    out: &mut impl Write,
    json_output: bool,
    session: SessionId,
    history: &History,
    project: &ProjectDataPaths,
) -> Result<()> {
    let state = &history.state;
    let registry = EstimatorRegistry::default();
    let latest = last_received(state, project)?;
    let latest = latest.as_ref().map(|(input, config)| (*input, config));
    let estimator = latest.map_or_else(
        || std::sync::Arc::clone(registry.fallback()),
        |(input, config)| registry.estimator_for(&input.adapter_id, config.model.as_str()),
    );
    let store = FsObjectStore::existing(objects_dir(project.dir()));
    let costs = history
        .epoch
        .as_ref()
        .map(|epoch| entry_costs(&store, state, epoch, latest, estimator.as_ref()))
        .transpose();
    let (costs, preparation_error) = match costs {
        Ok(costs) => (costs, None),
        // A host can record a result that no request can carry, such as a
        // plain-text projection. The entries are still worth reading, so
        // count what is stored and say why. An object that a shown entry is
        // missing still fails below, when its row reads it.
        Err(PreviewError::Prepare(error @ PrepareError::Materialize { .. })) => {
            (None, Some(ErrorChain::new(&error).to_string()))
        }
        Err(error) => return Err(error).context("counting the entries"),
    };
    let entries = state
        .context
        .head()
        .into_iter()
        .flat_map(|p| p.entries())
        .map(|e| {
            context_row(
                e,
                history,
                costs.as_ref(),
                project,
                estimator.as_ref(),
                json_output,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let total = entries
        .iter()
        .fold(0u64, |sum, e| sum.saturating_add(e.estimated_tokens));
    if json_output {
        return write_json(
            out,
            &json!({
                "session_id": session,
                "revision_id": state.head_revision_id,
                "estimator": estimator.family().as_str(),
                "estimated_entry_tokens": total,
                "preparation_error": preparation_error,
                "entries": entries
            }),
        );
    }
    let revision = state
        .head_revision_id
        .map_or_else(|| "empty".to_owned(), |id| id.to_string());
    writeln!(
        out,
        "Context {revision} ({} entries, {total} estimated tokens)",
        entries.len()
    )?;
    if let Some(error) = preparation_error {
        writeln!(
            out,
            "Estimates count the stored content. No request can carry it: {}",
            Escaped::line(error)
        )?;
    }
    for row in entries {
        writeln!(
            out,
            "{}  {}  ~{} tokens",
            row.entry.id(),
            row.entry.kind(),
            row.estimated_tokens
        )?;
        if let Some(content) = row.content {
            let text = match content {
                Value::String(text) => text,
                other => other.to_string(),
            };
            writeln!(out, "  {}", Escaped::line(text))?;
        }
        if let EntryBody::ScopeResult {
            represented_attempt_id,
            ..
        } = row.entry.body
        {
            writeln!(out, "  Result of {represented_attempt_id}")?;
        }
    }
    Ok(())
}

fn outcome_text(
    project: &ProjectDataPaths,
    outcome: Option<&Outcome>,
    origins: &ScopeTextOrigins,
    json_output: bool,
) -> Result<(Option<String>, BTreeMap<ProjectionId, String>)> {
    let Some(outcome) = outcome else {
        return Ok((None, BTreeMap::new()));
    };
    let narrative = outcome
        .narrative_ref
        .map(|reference| ScopeText::read(project, reference))
        .transpose()?
        .map(|text| {
            text.render(json_output, || {
                outcome
                    .projections
                    .iter()
                    .any(|p| origins.projection(outcome, p))
            })
        });
    let mut renderings = BTreeMap::new();
    for projection in &outcome.projections {
        if let Some(reference) = projection.content_ref {
            let content = ScopeText::read(project, reference)?
                .render(json_output, || origins.projection(outcome, projection));
            renderings.insert(projection.id, content);
        }
    }
    Ok((narrative, renderings))
}

fn show_scopes(
    out: &mut impl Write,
    json_output: bool,
    session: SessionId,
    state: &SessionState,
    origins: &ScopeTextOrigins,
    project: &ProjectDataPaths,
) -> Result<()> {
    let mut children = BTreeMap::<Option<AttemptId>, Vec<&ScopeAttempt>>::new();
    for attempt in state.attempts.attempts() {
        children
            .entry(attempt.parent_attempt_id)
            .or_default()
            .push(attempt);
    }
    let mut stack: Vec<_> = children
        .remove(&None)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .map(|a| (0usize, a))
        .collect();
    let mut rows = Vec::new();
    while let Some((depth, attempt)) = stack.pop() {
        let scope = state
            .scopes
            .get(attempt.scope_id)
            .context("missing scope for attempt")?;
        let goal = ScopeText::read(project, scope.shown_goal_ref())?
            .render(json_output, || origins.goal(state, scope));
        let closure = state.context.closure(attempt.id);
        let outcome = closure
            .and_then(|c| c.outcome_id)
            .map(|id| {
                state
                    .context
                    .outcome(id)
                    .with_context(|| format!("missing outcome {id}"))
            })
            .transpose()?;
        let (narrative, renderings) = outcome_text(project, outcome, origins, json_output)?;
        if json_output {
            rows.push(json!({
                "depth": depth,
                "scope": scope,
                "goal": goal,
                "attempt": attempt,
                "closure": closure,
                "outcome": outcome,
                "narrative": narrative,
                "projection_contents": renderings
            }));
        } else {
            let indent = "  ".repeat(depth);
            writeln!(out, "{indent}{} / {}  {goal}", scope.id(), attempt.id)?;
            if let Some(closure) = closure {
                writeln!(out, "{indent}  {}", labels::closure(closure.disposition))?;
            } else {
                writeln!(out, "{indent}  Open")?;
            }
            if let Some(outcome) = outcome {
                writeln!(
                    out,
                    "{indent}  Outcome {}  {}",
                    outcome.id,
                    narrative.as_deref().unwrap_or("")
                )?;
                for p in &outcome.projections {
                    let rendering = renderings.get(&p.id).map_or("", String::as_str);
                    writeln!(
                        out,
                        "{indent}    {}  {}  {rendering}",
                        Escaped::line(p.rung.as_str()),
                        p.id
                    )?;
                }
            }
        }
        stack.extend(
            children
                .remove(&Some(attempt.id))
                .unwrap_or_default()
                .into_iter()
                .rev()
                .map(|a| (depth + 1, a)),
        );
    }
    ensure!(
        children.is_empty(),
        "attempt tree contains unreachable attempts"
    );
    if json_output {
        write_json(out, &json!({"session_id":session, "attempts":rows}))?;
    } else if state.attempts.attempts().next().is_none() {
        writeln!(out, "No scope attempts")?;
    }
    Ok(())
}

#[cfg(test)]
mod scope_text_tests {
    use super::*;
    use proptest::prelude::*;

    fn stored(raw: &str, media_type: MediaType) -> ScopeText {
        ScopeText {
            raw: raw.to_owned(),
            media_type,
        }
    }

    fn render(raw: &str, media_type: MediaType, json_output: bool) -> String {
        stored(raw, media_type).render(json_output, || false)
    }

    #[test]
    fn only_pure_text_wrappers_are_unpacked() {
        let item = json!({"role":"user","content":[
            {"type":"text","text":"one"},
            {"type":"text","text":"two"}
        ]});
        let raw = item.to_string();
        assert_eq!(render(&raw, MediaType::JSON, false), "one\\ntwo");
        assert_eq!(render(&raw, MediaType::TEXT_UTF8, false), raw);
        let mut extra = item.clone();
        extra["content"][0]["citations"] = json!([{"source":"keep"}]);
        let mut mixed = item;
        mixed["content"][1] = json!({"type":"future","text":"keep"});
        for unknown in [extra.to_string(), mixed.to_string(), "{bad".to_owned()] {
            assert_eq!(render(&unknown, MediaType::JSON, false), unknown);
            assert_eq!(
                stored(&unknown, MediaType::TEXT_UTF8).render(false, || true),
                unknown
            );
        }
    }

    proptest! {
        #[test]
        fn each_storage_format_keeps_its_original_json_view(text in any::<String>()) {
            let literal = serde_json::to_string(&text).unwrap();
            let projection = serde_json::to_string(&Item::text(Role::User, &text)).unwrap();
            let line = render(&text, MediaType::TEXT_UTF8, false);
            prop_assert!(!line.chars().any(char::is_control));
            prop_assert_eq!(render(&text, MediaType::TEXT_UTF8, true), text);
            for raw in [literal, projection] {
                prop_assert_eq!(render(&raw, MediaType::JSON, false), line.as_str());
                prop_assert_eq!(stored(&raw, MediaType::TEXT_UTF8).render(false, || true), line.as_str());
                prop_assert_eq!(stored(&raw, MediaType::TEXT_UTF8).render(true, || true), raw.as_str());
                prop_assert_eq!(render(&raw, MediaType::JSON, true), raw);
            }
        }
    }
}
