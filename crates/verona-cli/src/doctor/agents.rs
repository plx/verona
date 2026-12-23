//! Agent files that a session would skip or import only in part (#1276).

use super::{Report, Status};
use crate::run::profiles::{self, Found};
use std::path::Path;
use verona_catalog::refresh::CatalogCache;
use verona_commands::claude::Sources;
use verona_config::paths::StorageLayout;

const NAME: &str = "layouts.agent";

/// Reads the same files as a session in `cwd`. A session reads them before
/// anyone trusts the checkout, so none is left out for that reason.
///
/// The log hides the path, the field and the reason, so startup warnings
/// point here for them. A field's value stays out of the report too.
pub(super) fn check(report: &mut Report, cwd: &Path, layout: &StorageLayout, claude: bool) {
    let mut sources = None;
    if !claude {
        report.add(
            NAME,
            Status::Ok,
            "Agent files for Claude Code are not checked or loaded: disabled by configuration.",
            None,
        );
    } else if let Ok(loaded) = CatalogCache::new(layout.cache_dir()).load() {
        sources = Some(Sources {
            models: profiles::aliases(&loaded.catalog),
            // The tools only decide what an agent may use, not whether its file
            // loads.
            ..Sources::default()
        });
    } else {
        report.add(
            NAME,
            Status::Warning,
            "Agent files for Claude Code are not checked, because the model catalog does not load.",
            None,
        );
    }
    let Found { native, claude } = profiles::discover(layout, cwd, sources.as_ref());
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
    let mut files: Vec<_> = skipped.chain(partial).collect();
    // One line for all the tools that a file's list has in vain.
    files.dedup();
    for (path, state, reason) in files {
        let message = format!("{} ({state}: {reason})", path.display());
        report.add(NAME, Status::Warning, message, None);
    }
}
