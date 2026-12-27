//! Authorize every source and destination in a built-in patch before scheduling it (#202),
//! and refuse any call that names a path the model may not see (#873).

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use verona_content::block::ToolCallBlock;
use verona_exec::{env::ResolvedPath, shell_tool::SharedEnvironment};
use verona_permissions::{
    matcher::{Decision, Matcher, ToolInfo},
    paths::{Access, CheckedPath, PathPolicy},
};
use verona_tools::{registry::RegisteredTool, result::ToolResult};
use verona_tools_fs::visibility::{AgentAccess, AgentExclusion};
use verona_tools_patch::{Patch, tool::PatchAccess};

use super::{AgentLoop, Effect, Refusal, stricter};
use crate::{
    controls::{SettingsError, read_object},
    prepare::FrozenModelConfig,
};
use verona_types::{BuiltinTool, PermissionMode};

pub(super) struct Arguments {
    pub args: Value,
    pub decision: Decision,
    pub denied: Option<Refusal>,
    pub access: Option<PatchAccess>,
    /// The path policy's answer for the tool's path argument, when it has one
    /// and the policy allowed it.
    pub path: Option<CheckedPath>,
}

/// A path that a call names, to ask whether the model may see it.
struct NamedPath {
    /// The path resolved lexically inside the environment's roots.
    absolute: ResolvedPath,
    /// The path as the call's tool shows it in a refusal.
    shown: String,
}

/// One source or destination in a patch, in each spelling that permission
/// rules may name.
struct CheckedTarget {
    /// The path as the patch spells it.
    given: PathBuf,
    /// The path resolved lexically inside the environment's roots.
    absolute: ResolvedPath,
    /// The canonical path that the path policy allowed, and the names the
    /// path had on the way there.
    checked: CheckedPath,
}

fn evaluate(
    info: &ToolInfo,
    call: &ToolCallBlock,
    matcher: &Matcher,
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
    mode: PermissionMode,
) -> (Arguments, Vec<NamedPath>) {
    let mut named = Vec::new();
    let mut checked = || -> Result<_, Refusal> {
        let env =
            env.ok_or_else(|| Refusal::other("patch requires a configured execution environment"))?;
        let paths =
            paths.ok_or_else(|| Refusal::other("patch requires a workspace path policy"))?;
        let patch = Patch::parse(
            call.arguments["patch"]
                .as_str()
                .ok_or_else(|| Refusal::other("patch must be a string"))?,
        )
        .map_err(|e| Refusal::other(e.to_string()))?;
        let mut targets = Vec::new();
        let planned = patch
            .plan_paths(env.as_ref())
            .map_err(|e| Refusal::environment(e, env.roots()))?;
        named = planned
            .iter()
            .map(|planned| NamedPath {
                shown: planned.given.display().to_string(),
                absolute: planned.absolute.clone(),
            })
            .collect();
        for planned in planned {
            let target = &planned.absolute;
            let checked = match planned.removed_ancestor.as_deref() {
                Some(removed) => paths.check_after_unlink(target, removed, Access::Write),
                None => paths.check(target, Access::Write),
            };
            let checked = checked.map_err(|violation| {
                Refusal::path(violation, target, Access::Write, paths, Some(env.roots()))
            })?;
            super::require_utf8("patch", &checked)?;
            targets.push(CheckedTarget {
                given: planned.given.to_owned(),
                absolute: planned.absolute,
                checked,
            });
        }
        let allowed = targets
            .iter()
            .map(|t| (t.given.clone(), t.checked.canonical().to_path_buf()))
            .collect::<BTreeMap<_, _>>();
        Ok((PatchAccess::new(Arc::clone(env), allowed), targets))
    };
    let checked = checked();
    let arguments = match checked {
        Ok((access, targets)) => {
            // Allow rules must cover every path. A deny on either spelling or
            // either of the underlying file editing tools applies to the call.
            // A name the path only had on the way through links counts for
            // deny and ask rules alone, as in `decide_paths`.
            let spelled = |spelling: fn(&CheckedTarget) -> &Path| -> Vec<&Path> {
                targets.iter().map(spelling).collect()
            };
            let arguments =
                |paths: &[&Path]| json!({"patch":call.arguments["patch"],"paths":paths});
            let args = arguments(&spelled(|t| t.checked.canonical()));
            let mut decision = matcher.decide(info, &args, mode);
            let on_the_way: Vec<&Path> = targets
                .iter()
                .flat_map(|t| t.checked.route())
                .map(PathBuf::as_path)
                .collect();
            for (paths, only_rules) in [
                (spelled(|t| &t.given), false),
                (spelled(|t| &t.absolute), false),
                (spelled(|t| t.checked.canonical()), false),
                (on_the_way, true),
            ] {
                let named = matcher.decide(info, &arguments(&paths), mode);
                if !only_rules || named.matched_rule().is_some() {
                    decision = stricter(decision, named);
                }
                let underlying = json!({"path":paths});
                for tool in [BuiltinTool::Edit, BuiltinTool::Write] {
                    let info = ToolInfo::new(tool.name()).path_arg("path").edits_files();
                    let underlying_decision = matcher.decide(&info, &underlying, mode);
                    if underlying_decision.matched_rule().is_some() {
                        decision = stricter(decision, underlying_decision);
                    }
                }
            }
            Arguments {
                args,
                decision,
                denied: None,
                access: Some(access),
                path: None,
            }
        }
        Err(refusal) => Arguments {
            args: call.arguments.clone(),
            decision: matcher.decide(info, &call.arguments, mode),
            denied: Some(match refused_by_name(&named, paths, env) {
                Some(model) => refusal.worded_as(model),
                None => refusal,
            }),
            access: None,
            path: None,
        },
    };
    (arguments, named)
}

/// The refusal of the first path in a patch that is refused whatever is there.
///
/// The model reads it for a patch that the path policy refuses. The policy
/// stops at the first path that it refuses, which can be a hidden link before
/// this one, and with nothing there it stops here.
fn refused_by_name(
    named: &[NamedPath],
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
) -> Option<Refusal> {
    let (paths, roots) = (paths?, env?.roots());
    named.iter().find_map(|NamedPath { absolute, .. }| {
        let violation = paths.refused_by_name(absolute, Access::Write)?;
        let refusal = Refusal::path(violation, absolute, Access::Write, paths, Some(roots));
        // A protected name behind a link can come after a hidden one.
        (!refusal.tells_what_is_there()).then_some(refusal)
    })
}

/// What the model reads for a refused call to a reading tool whose path goes on
/// below a file that the tool may not read: the words for the same path with
/// nothing at that file. `None` for any other call, and for a `tool` that has no
/// words of its own for a missing path.
///
/// An ask rule for the path counts as answered with yes, since nobody is asked
/// about a call that is refused.
fn nothing_there(
    tool: &RegisteredTool,
    info: &ToolInfo,
    call: &ToolCallBlock,
    matcher: &Matcher,
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
    mode: PermissionMode,
) -> Option<Refusal> {
    if info.edits_files {
        return None;
    }
    let (paths, env) = (paths?, env?);
    let NamedPath { absolute, shown } = named_path(info, call, env)?;
    // The words for a name that is refused whatever is there are right already.
    if paths.refused_by_name(&absolute, Access::Read).is_some() {
        return None;
    }
    let below = paths.below_file(&absolute, Access::Read)?;
    let names = match below.path_names {
        Ok(names) => names,
        Err(violation) => {
            let (access, roots) = (Access::Read, Some(env.roots()));
            return Some(Refusal::path(violation, &absolute, access, paths, roots));
        }
    };
    let field = info.path_args.first()?;
    // `check_argument_path` refuses these next.
    if names.iter().any(|name| name.to_str().is_none()) {
        return Some(Refusal::not_utf8(field));
    }
    let decide = |call: &ToolCallBlock, names: &[PathBuf]| {
        let (canonical, route) = names.split_first()?;
        let canonical = super::with_path(&call.arguments, field, canonical);
        Some(super::call_decision(
            Some(tool),
            matcher,
            info,
            call,
            &canonical,
            route,
            mode,
        ))
    };
    let mut on_the_file = call.clone();
    on_the_file.arguments = super::with_path(&call.arguments, field, below.file_names.first()?);
    let is_denied = |decision: &Decision| decision.effect == Effect::Deny;
    if !below.is_protected && !is_denied(&decide(&on_the_file, &below.file_names)?) {
        return None;
    }
    let decision = decide(call, &names)?;
    if is_denied(&decision) {
        return Some(Refusal::permission(decision.explanation()));
    }
    tool.tool()
        .missing_path_text(&shown, &env.roots().display(&absolute))
        .map(Refusal::NothingThere)
}

/// The path that a call to a tool other than `apply_patch` names, in `env`.
///
/// It is `None` for a tool that runs a command. Such a tool names the
/// directory that the command starts in, and the command can go anywhere from
/// there without asking the filter.
fn named_path(info: &ToolInfo, call: &ToolCallBlock, env: &SharedEnvironment) -> Option<NamedPath> {
    if info.command_arg.is_some() {
        return None;
    }
    // An argument of another type, or one that does not resolve, was refused
    // with the path policy.
    let given = match call.arguments.get(info.path_args.first()?) {
        None | Some(Value::Null) => ".",
        Some(given) => given.as_str()?,
    };
    let absolute = env.resolve(Path::new(given)).ok()?;
    // The tools that change a file name it relative to the root.
    let shown = if info.edits_files {
        env.roots().display(&absolute)
    } else {
        given.to_owned()
    };
    Some(NamedPath { absolute, shown })
}

/// What a patch did last with the file it names `absolute`, as `PatchTool`
/// reports it: "wrote" or "removed". `None` when it did not get that far, and
/// for the result of another tool.
pub(super) fn last_action<'a>(result: &'a ToolResult, absolute: &Path) -> Option<&'a str> {
    let files = result.structured.as_ref()?["files"].as_array()?;
    files
        .iter()
        .rev()
        .find(|file| file["path"].as_str().map(Path::new) == Some(absolute))?["action"]
        .as_str()
}

impl AgentLoop {
    /// Holds the paths that a call names against the path policy, the
    /// permission rules and what the model may see.
    ///
    /// A call that names a hidden path is refused here, so that nobody is
    /// asked to approve a call that its tool then refuses. The file tools and
    /// `lsp` ask the filter again when they run, since the files can change in
    /// between.
    ///
    /// The path policy speaks first, and what it finds behind a link can tell
    /// that a hidden link is there. So the model reads the filter's answer for
    /// such a path, which is the one for a hidden path with nothing there. If
    /// the filter finds no more than a loop of links, the policy's words stay.
    pub(super) async fn checked_arguments(
        &self,
        info: &ToolInfo,
        call: &ToolCallBlock,
        matcher: &Matcher,
        paths: Option<&Arc<PathPolicy>>,
        env: Option<&SharedEnvironment>,
        mode: PermissionMode,
    ) -> Arguments {
        let (mut checked, named) = self.ruled_arguments(info, call, matcher, paths, env, mode);
        // There is no path to ask about unless the path policy looked at it.
        // The caller gives no policy for a call that it refuses already.
        let Some(env) = env else {
            return checked;
        };
        checked.denied = match checked.denied {
            None => self.hidden_path(info, &named, env, false).await,
            Some(refusal) if refusal.tells_what_is_there() => {
                match self.hidden_path(info, &named, env, true).await {
                    None => Some(refusal),
                    Some(hidden) => Some(refusal.worded_as(hidden)),
                }
            }
            denied => denied,
        };
        checked
    }

    /// The refusal for the first of these paths that the model may not see.
    ///
    /// The filter follows the links in a path itself, and also looks at the
    /// spelling that the disk has for each name.
    ///
    /// `is_refused` says that the path policy refuses the call already, and
    /// only the words are open. Then a path that is a loop of links and has no
    /// hidden name is passed over. Otherwise it is refused like a hidden one,
    /// since its names cannot all be checked.
    async fn hidden_path(
        &self,
        info: &ToolInfo,
        named: &[NamedPath],
        env: &SharedEnvironment,
        is_refused: bool,
    ) -> Option<Refusal> {
        let visibility = &self.scheduler.visibility;
        let access = if info.edits_files {
            AgentAccess::Write
        } else {
            AgentAccess::Read
        };
        for path in named {
            if is_refused {
                let exclusion = visibility.exclusion(env.as_ref(), &path.absolute, false);
                if exclusion.await == Some(AgentExclusion::TooManyLinks) {
                    continue;
                }
            }
            let reason = visibility
                .reason_to_refuse(env.as_ref(), &path.absolute, &path.shown, access)
                .await;
            if let Some(reason) = reason {
                return Some(Refusal::permission(reason));
            }
        }
        None
    }

    /// Holds the paths that a call names against the path policy and the
    /// permission rules, and returns them.
    fn ruled_arguments(
        &self,
        info: &ToolInfo,
        call: &ToolCallBlock,
        matcher: &Matcher,
        paths: Option<&Arc<PathPolicy>>,
        env: Option<&SharedEnvironment>,
        mode: PermissionMode,
    ) -> (Arguments, Vec<NamedPath>) {
        if call.name.as_str() == BuiltinTool::ApplyPatch.name()
            && self
                .setup
                .tools
                .get(call.name.as_str())
                .is_some_and(|tool| tool.origin() == &verona_tools::registry::ToolOrigin::Builtin)
        {
            return evaluate(info, call, matcher, paths, env, mode);
        }
        let mut args = call.arguments.clone();
        let (path, denied) = match paths
            .map(|p| super::check_argument_path(info, &mut args, p, env))
        {
            None => (None, None),
            Some(Ok(path)) => (path, None),
            Some(Err(denied)) => {
                let tool = self.setup.tools.get(call.name.as_str());
                let model = tool
                    .and_then(|tool| nothing_there(tool, info, call, matcher, paths, env, mode));
                let denied = match model {
                    Some(model) => denied.with_nothing_there(model),
                    None => denied,
                };
                (None, Some(denied))
            }
        };
        let route = path.as_ref().map_or(&[][..], CheckedPath::route);
        let decision = super::call_decision(
            self.setup.tools.get(call.name.as_str()),
            matcher,
            info,
            call,
            &args,
            route,
            mode,
        );
        let named = env
            .filter(|_| path.is_some() || denied.is_some())
            .and_then(|env| named_path(info, call, env));
        let checked = Arguments {
            args,
            decision,
            denied,
            access: None,
            path,
        };
        (checked, named.into_iter().collect())
    }

    /// The refusal for an edit tool that `invocation` was not offered.
    ///
    /// # Errors
    ///
    /// The frozen model configuration, which says what was offered, could not
    /// be read. That is a fault of the store and not a mistake of the model.
    pub(super) fn edit_denial(
        &self,
        invocation: verona_model::id::InvocationId,
        name: &str,
    ) -> Result<Option<String>, SettingsError> {
        if !matches!(
            BuiltinTool::from_name(name),
            Some(BuiltinTool::ApplyPatch | BuiltinTool::Edit | BuiltinTool::MultiEdit)
        ) {
            return Ok(None);
        }
        if self.setup.preamble.editing.is_none() {
            // Old epochs must keep the interface that was actually frozen.
            return Ok((name == BuiltinTool::ApplyPatch.name()
                && !self
                    .setup
                    .preamble
                    .base
                    .tools
                    .iter()
                    .any(|t| t.spec.name() == name))
            .then(|| "apply_patch is unavailable in this epoch".into()));
        }
        let Some(record) = self.session.state().invocations.get(invocation) else {
            return Ok(Some(format!("{name} requires a recorded invocation")));
        };
        let config: FrozenModelConfig = read_object(&self.session, record.input.model_config_ref)?;
        let offered = config.edit_style.is_some_and(|style| style.offers(name));
        Ok((!offered).then(|| format!("{name} was not offered to this invocation")))
    }
}
