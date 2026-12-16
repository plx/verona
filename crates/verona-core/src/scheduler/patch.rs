//! Authorize every source and destination in a built-in patch before scheduling it (#202).

use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use verona_content::block::ToolCallBlock;
use verona_exec::shell_tool::SharedEnvironment;
use verona_permissions::{
    matcher::{Decision, Matcher, ToolInfo},
    paths::{Access, PathPolicy},
};
use verona_tools_patch::{Patch, tool::PatchAccess};

use super::{AgentLoop, Mode, Refusal, stricter};

pub(super) struct Arguments {
    pub args: Value,
    pub decision: Decision,
    pub denied: Option<Refusal>,
    pub access: Option<PatchAccess>,
}

fn evaluate(
    info: &ToolInfo,
    call: &ToolCallBlock,
    matcher: &Matcher,
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
    mode: Mode,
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
        let mut allowed = BTreeMap::new();
        let mut lexical = Vec::new();
        let mut absolute = Vec::new();
        let mut canonical = Vec::new();
        for planned in patch
            .plan_paths(env.as_ref())
            .map_err(|e| Refusal::environment(&e))?
        {
            let target = &planned.absolute;
            let checked = match planned.removed_ancestor.as_deref() {
                Some(removed) => paths.check_after_unlink(target, removed, Access::Write),
                None => paths.check(target, Access::Write),
            };
            let actual = checked.map_err(|e| Refusal::path(&e))?.canonical;
            lexical.push(planned.given.to_owned());
            absolute.push(planned.absolute);
            canonical.push(actual.clone());
            allowed.insert(planned.given.to_owned(), actual);
        }
        Ok((
            PatchAccess::new(env.clone(), allowed),
            lexical,
            absolute,
            canonical,
        ))
    };
    match checked() {
        Ok((access, lexical, absolute, canonical)) => {
            // Allow rules must cover every path. A deny on either spelling or
            // either of the underlying file editing tools applies to the call.
            let arguments =
                |paths: &[PathBuf]| json!({"patch":call.arguments["patch"],"paths":paths});
            let args = arguments(&canonical);
            let mut decision = matcher.decide(info, &args, mode);
            for paths in [&lexical, &absolute, &canonical] {
                let named = arguments(paths);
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
            }
        }
        Err(reason) => Arguments {
            args: call.arguments.clone(),
            decision: matcher.decide(info, &call.arguments, mode),
            denied: Some(reason),
            access: None,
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
        mode: Mode,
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
        let denied = paths.and_then(|p| super::check_argument_path(info, &mut args, p, env).err());
        let decision = super::call_decision(matcher, info, call, &args, mode);
        Arguments {
            args,
            decision,
            denied,
            access: None,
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
