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

use super::{AgentLoop, Mode, stricter};

pub(super) struct Arguments {
    pub args: Value,
    pub decision: Decision,
    pub denied: Option<String>,
    pub access: Option<PatchAccess>,
}

pub(super) fn evaluate(
    info: &ToolInfo,
    call: &ToolCallBlock,
    matcher: &Matcher,
    paths: Option<&Arc<PathPolicy>>,
    env: Option<&SharedEnvironment>,
    mode: Mode,
) -> Arguments {
    let mut args = call.arguments.clone();
    let mut decision = matcher.decide(info, &args, mode);
    let checked = || -> Result<_, String> {
        let env = env.ok_or("patch requires a configured execution environment")?;
        let paths = paths.ok_or("patch requires a workspace path policy")?;
        let patch = Patch::parse(
            call.arguments["patch"]
                .as_str()
                .ok_or("patch must be a string")?,
        )
        .map_err(|e| e.to_string())?;
        let mut allowed = BTreeMap::new();
        let mut lexical = Vec::new();
        let mut absolute = Vec::new();
        let mut canonical = Vec::new();
        for given in patch.paths() {
            let target = env.resolve(given).map_err(|e| e.to_string())?;
            let actual = paths
                .check(&target, Access::Write)
                .map_err(|e| e.to_string())?
                .canonical;
            lexical.push(given.to_owned());
            absolute.push(target);
            canonical.push(actual.clone());
            allowed.insert(given.to_owned(), actual);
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
            args = arguments(&canonical);
            decision = matcher.decide(info, &args, mode);
            for paths in [&lexical, &absolute, &canonical] {
                let named = arguments(paths);
                decision = stricter(decision, matcher.decide(info, &named, mode));
                let underlying = json!({"path":paths});
                for tool in ["edit", "write"] {
                    let info = ToolInfo::new(tool).path_arg("path").edits_files();
                    decision = stricter(decision, matcher.decide(&info, &underlying, mode));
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
            args,
            decision,
            denied: Some(reason),
            access: None,
        },
    }
}

impl AgentLoop {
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
