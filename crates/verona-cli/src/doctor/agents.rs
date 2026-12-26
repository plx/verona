//! Agent files that a session would skip, import only in part or not use, because
//! another one has the same name (#1276, #1328, #1370, #1372).

use super::{Report, Status};
use crate::{
    run::profiles,
    settings::{ProjectFiles, catalog, providers::chat::Clients},
};
use std::collections::BTreeSet;
use verona_config::{load::Config, paths::StorageLayout};
use verona_instructions::DiscoverError;
use verona_types::{AbsolutePath, error::ErrorChain};

const NAME: &str = "layouts.agent";

/// Reads the same files as a session in `cwd`. A session reads them before
/// anyone trusts the checkout, so none is left out for that reason.
///
/// The log hides the path, the field and the reason, so startup warnings
/// point here for them. A field's value stays out of the report too.
pub(super) fn check(
    report: &mut Report,
    cwd: &AbsolutePath,
    layout: &StorageLayout,
    files: &ProjectFiles,
    host: &Config,
    claude: bool,
) -> Result<(), DiscoverError> {
    let sources = if claude {
        // Only Anthropic's models have a short name, so the host's deployments
        // do not matter here. Invalid ones have a check of their own.
        let chat = Clients::load(host).unwrap_or_default();
        match catalog::load(layout, &chat) {
            // The host's tools only decide what an agent may use, not whether
            // its file loads.
            Ok(current) => Some(profiles::sources(
                BTreeSet::new(),
                profiles::aliases(&current.catalog),
            )),
            Err(error) => {
                let message = format!(
                    "Agent files for Claude Code are not checked, because the model catalog does not load: {}",
                    ErrorChain::new(&error)
                );
                report.add(NAME, Status::Warning, message, None);
                None
            }
        }
    } else {
        report.add(
            NAME,
            Status::Ok,
            "Agent files for Claude Code are not checked or loaded: disabled by configuration.",
            None,
        );
        None
    };
    let found = profiles::discover(layout, cwd, files, sources.as_ref())?;
    for problem in found.native.iter().chain(&found.claude) {
        let reason = problem.cause.without_values();
        let message = format!("{} (skipped: {reason})", problem.path.display());
        report.add(NAME, Status::Warning, message, None);
    }
    // Several tools in one list can give the same message.
    let mut shown = BTreeSet::new();
    for warning in &found.partial {
        let left_out = profiles::left_out(&warning.message);
        let message = format!("{} (imported in part: {left_out})", warning.path.display());
        if shown.insert(message.clone()) {
            report.add(NAME, Status::Warning, message, None);
        }
    }
    // One file can replace another on purpose, so this is no warning.
    for (path, used) in found.unused() {
        let message = format!(
            "{} (not used: {} has the same name)",
            path.display(),
            used.display()
        );
        report.add(NAME, Status::Ok, message, None);
    }
    Ok(())
}
