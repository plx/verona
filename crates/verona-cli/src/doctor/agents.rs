//! Agent files that a session would skip or import only in part (#1276, #1370).

use super::{Report, Status};
use crate::run::profiles::{self, Found};
use std::{collections::BTreeSet, path::Path};
use verona_catalog::refresh::CatalogCache;
use verona_commands::claude::Sources;
use verona_config::paths::StorageLayout;
use verona_instructions::DiscoverError;
use verona_types::error::ErrorChain;

const NAME: &str = "layouts.agent";

/// Reads the same files as a session in `cwd`. A session reads them before
/// anyone trusts the checkout, so none is left out for that reason.
///
/// The log hides the path, the field and the reason, so startup warnings
/// point here for them. A field's value stays out of the report too.
pub(super) fn check(
    report: &mut Report,
    cwd: &Path,
    layout: &StorageLayout,
    claude: bool,
) -> Result<(), DiscoverError> {
    let sources = if claude {
        match CatalogCache::new(layout.cache_dir()).load() {
            Ok(loaded) => Some(Sources {
                models: profiles::aliases(&loaded.catalog),
                // The tools only decide what an agent may use, not whether its
                // file loads.
                ..Sources::default()
            }),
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
    let Found { native, claude } = profiles::discover(layout, cwd, sources.as_ref())?;
    let (problems, warnings) =
        claude.map_or_default(|imported| (imported.problems, imported.warnings));
    let skipped = native
        .problems
        .into_iter()
        .chain(problems)
        .map(|problem| (problem.path, "skipped", problem.cause.without_values()));
    let partial = warnings.into_iter().map(|warning| {
        let left_out = profiles::left_out(&warning.message);
        (warning.path, "imported in part", left_out)
    });
    // Several tools in one list can give the same message. If the project's
    // root is the home directory, a session finds its files for Claude Code twice.
    let mut shown = BTreeSet::new();
    for (path, state, reason) in skipped.chain(partial) {
        let message = format!("{} ({state}: {reason})", path.display());
        if shown.insert(message.clone()) {
            report.add(NAME, Status::Warning, message, None);
        }
    }
    Ok(())
}
