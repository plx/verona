//! Authorize every source and destination in a built-in patch before scheduling it (#202).

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use verona_content::block::ToolCallBlock;
use verona_exec::shell_tool::SharedEnvironment;
use verona_permissions::{
    matcher::{Decision, Matcher, ToolInfo},
    paths::{Access, CheckedPath, PathPolicy},
};
use verona_tools_patch::{Patch, tool::PatchAccess};

use super::{AgentLoop, Refusal, stricter};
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

/// One source or destination in a patch, in each spelling that permission
/// rules may name.
struct CheckedTarget {
    /// The path as the patch spells it.
    given: PathBuf,
    /// The path resolved lexically inside the environment's roots.
    absolute: PathBuf,
    /// The canonical path that the path policy allowed.
    canonical: PathBuf,
}

fn evaluate(
    info: &ToolInfo,
    call: &ToolCallBlock,
    matcher: &Matcher,
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
    mode: PermissionMode,
) -> Arguments {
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
            let canonical = checked
                .map_err(|e| Refusal::path(&e))?
                .canonical()
                .to_path_buf();
            targets.push(CheckedTarget {
                given: planned.given.to_owned(),
                absolute: planned.absolute,
                canonical,
            });
        }
        let allowed = targets
            .iter()
            .map(|t| (t.given.clone(), t.canonical.clone()))
            .collect::<BTreeMap<_, _>>();
        Ok((PatchAccess::new(env.clone(), allowed), targets))
    };
    match checked() {
        Ok((access, targets)) => {
            // Allow rules must cover every path. A deny on either spelling or
            // either of the underlying file editing tools applies to the call.
            let spelled = |spelling: fn(&CheckedTarget) -> &Path| -> Vec<&Path> {
                targets.iter().map(spelling).collect()
            };
            let arguments =
                |paths: &[&Path]| json!({"patch":call.arguments["patch"],"paths":paths});
            let args = arguments(&spelled(|t| &t.canonical));
            let mut decision = matcher.decide(info, &args, mode);
            for paths in [
                spelled(|t| &t.given),
                spelled(|t| &t.absolute),
                spelled(|t| &t.canonical),
            ] {
                let named = arguments(&paths);
                decision = stricter(decision, matcher.decide(info, &named, mode));
                let underlying = json!({"path":paths});
                for tool in ["edit", "write"] {
                    let info = ToolInfo::new(tool).path_arg("path").edits_files();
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
        Err(reason) => Arguments {
            args: call.arguments.clone(),
            decision: matcher.decide(info, &call.arguments, mode),
            denied: Some(reason),
            access: None,
            path: None,
        },
    }
}

impl AgentLoop {
    pub(super) fn checked_arguments(
        &self,
        info: &ToolInfo,
        call: &ToolCallBlock,
        matcher: &Matcher,
        paths: Option<&Arc<PathPolicy>>,
        env: Option<&SharedEnvironment>,
        mode: PermissionMode,
    ) -> Arguments {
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
        let decision = super::call_decision(matcher, info, call, &args, mode);
        Arguments {
            args,
            decision,
            denied,
            access: None,
            path,
        }
    }

    pub(super) fn edit_denial(
        &self,
        invocation: verona_model::id::InvocationId,
        name: &str,
    ) -> Option<String> {
        if !matches!(name, "apply_patch" | "edit" | "multi_edit") {
            return None;
        }
        if self.setup.preamble.editing.is_none() {
            // Old epochs must keep the interface that was actually frozen.
            return (name == "apply_patch"
                && !self
                    .setup
                    .preamble
                    .base
                    .tools
                    .iter()
                    .any(|t| t.spec.name() == name))
            .then(|| "apply_patch is unavailable in this epoch".into());
        }
        let Some(record) = self.session.state().invocations.get(invocation) else {
            return Some(format!("{name} requires a recorded invocation"));
        };
        let digest =
            verona_store::objects::Digest::from_bytes(*record.input.model_config_ref.digest());
        let style = self
            .session
            .store()
            .get(&digest)
            .ok()
            .and_then(|o| {
                serde_json::from_slice::<crate::prepare::FrozenModelConfig>(&o.bytes).ok()
            })
            .and_then(|f| f.edit_style);
        if style.is_some_and(|s| s.offers(name)) {
            None
        } else {
            Some(format!("{name} was not offered to this invocation"))
        }
    }
}
