//! Authorize every source and destination in a built-in patch before scheduling it (#202),
//! and refuse any call that names a path the model may not see (#873).

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    iter,
    path::{Path, PathBuf},
    sync::Arc,
};
use verona_content::block::ToolCallBlock;
use verona_exec::shell_tool::SharedEnvironment;
use verona_permissions::{
    matcher::{Decision, Matcher, ToolInfo},
    paths::{Access, CheckedPath, PathPolicy},
};
use verona_tools_fs::visibility::AgentAccess;
use verona_tools_patch::{Patch, tool::PatchAccess};

use super::{AgentLoop, Refusal, stricter};
use crate::{
    controls::{SettingsError, read_object},
    prepare::FrozenModelConfig,
};
use verona_types::PermissionMode;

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
    absolute: PathBuf,
    /// The canonical path that the path policy allowed.
    canonical: PathBuf,
    /// The path as the call's tool shows it in a refusal.
    shown: String,
}

/// One source or destination in a patch, in each spelling that permission
/// rules may name.
struct CheckedTarget {
    /// The path as the patch spells it.
    given: PathBuf,
    /// The path resolved lexically inside the environment's roots.
    absolute: PathBuf,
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
    let checked = || -> Result<_, Refusal> {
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
        for planned in patch
            .plan_paths(env.as_ref())
            .map_err(|e| Refusal::environment(&e))?
        {
            let target = &planned.absolute;
            let checked = match planned.removed_ancestor.as_deref() {
                Some(removed) => paths.check_after_unlink(target, removed, Access::Write),
                None => paths.check(target, Access::Write),
            };
            let checked = checked.map_err(|e| Refusal::path(&e))?;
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
        Ok((PatchAccess::new(env.clone(), allowed), targets))
    };
    match checked() {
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
                for tool in ["edit", "write"] {
                    let info = ToolInfo::new(tool).path_arg("path").edits_files();
                    let underlying_decision = matcher.decide(&info, &underlying, mode);
                    if underlying_decision.matched_rule().is_some() {
                        decision = stricter(decision, underlying_decision);
                    }
                }
            }
            let checked = Arguments {
                args,
                decision,
                denied: None,
                access: Some(access),
                path: None,
            };
            let named = targets.into_iter().map(|target| NamedPath {
                shown: target.given.display().to_string(),
                absolute: target.absolute,
                canonical: target.checked.canonical().to_owned(),
            });
            (checked, named.collect())
        }
        Err(reason) => {
            let refused = Arguments {
                args: call.arguments.clone(),
                decision: matcher.decide(info, &call.arguments, mode),
                denied: Some(reason),
                access: None,
                path: None,
            };
            (refused, Vec::new())
        }
    }
}

/// The path that a call to a tool other than `apply_patch` names, in `env`,
/// for which the path policy gave `checked`.
///
/// It is `None` for a tool that runs a command. Such a tool names the
/// directory that the command starts in, and the command can go anywhere from
/// there without asking the filter.
fn named_path(
    info: &ToolInfo,
    call: &ToolCallBlock,
    env: &SharedEnvironment,
    checked: &CheckedPath,
) -> Option<NamedPath> {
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
    Some(NamedPath {
        absolute,
        canonical: checked.canonical().to_owned(),
        shown,
    })
}

impl AgentLoop {
    /// Holds the paths that a call names against the path policy, the
    /// permission rules and what the model may see.
    ///
    /// A call that names a hidden path is refused here, so that nobody is
    /// asked to approve a call that its tool then refuses. The file tools and
    /// `lsp` ask the filter again when they run, since the files can change in
    /// between.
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
        // There is no path to ask about unless the path policy allowed it. The
        // caller gives no policy for a call that it refuses already.
        if checked.denied.is_none()
            && let Some(env) = env
        {
            checked.denied = self.hidden_path(info, &named, env).await;
        }
        checked
    }

    /// The refusal for the first of these paths that the model may not see.
    ///
    /// The filter follows the links in a path itself, and takes each name as
    /// spelled. The canonical path also has the letter case that the disk
    /// has, which another spelling can differ from on macOS.
    async fn hidden_path(
        &self,
        info: &ToolInfo,
        named: &[NamedPath],
        env: &SharedEnvironment,
    ) -> Option<Refusal> {
        let visibility = &self.scheduler.visibility;
        let access = if info.edits_files {
            AgentAccess::Write
        } else {
            AgentAccess::Read
        };
        for path in named {
            let stored = (path.canonical != path.absolute).then_some(&path.canonical);
            for name in iter::once(&path.absolute).chain(stored) {
                let reason = visibility
                    .reason_to_refuse(env.as_ref(), name, &path.shown, access)
                    .await;
                if let Some(reason) = reason {
                    return Some(Refusal::permission(reason));
                }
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
        if call.name == "apply_patch"
            && self
                .setup
                .tools
                .get(&call.name)
                .is_some_and(|tool| tool.origin() == &verona_tools::registry::ToolOrigin::Builtin)
        {
            return evaluate(info, call, matcher, paths, env, mode);
        }
        let mut args = call.arguments.clone();
        let (path, denied) =
            match paths.map(|p| super::check_argument_path(info, &mut args, p, env)) {
                None => (None, None),
                Some(Ok(path)) => (path, None),
                Some(Err(denied)) => (None, Some(denied)),
            };
        let decision = super::call_decision(matcher, info, call, &args, path.as_ref(), mode);
        let named = env
            .zip(path.as_ref())
            .and_then(|(env, checked)| named_path(info, call, env, checked));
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
        if !matches!(name, "apply_patch" | "edit" | "multi_edit") {
            return Ok(None);
        }
        if self.setup.preamble.editing.is_none() {
            // Old epochs must keep the interface that was actually frozen.
            return Ok((name == "apply_patch"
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
