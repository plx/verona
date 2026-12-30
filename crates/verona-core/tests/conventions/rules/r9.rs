//! Direct backend access in application and test code (#1067).
//!
//! R9 checks written syntax. Checked expansions use native primitives and
//! remain legitimate. Clippy checks resolved entry points, including writes
//! where only rustc knows the type. A spelling with no receiver evidence or
//! a possible loss of type in a checked argument is advisory.

pub(crate) mod infrastructure;
mod tests;

use verona_types::Blake3Digest;

use super::Finding;
use crate::scan::{
    Facts,
    logging::{Route, Site},
};

const FIX: &str =
    "emit through verona_log and keep raw observers, dispatch and export in their reviewed owners";

/// Match the exact spelling, containing items and token payload, independently
/// of comments and source line numbers. Never print literal field values.
fn key(site: &Site) -> String {
    let area = if site.test { "test" } else { "prod" };
    let scope = if site.scope.is_empty() {
        "file"
    } else {
        &site.scope
    };
    let mut result = format!("{area} {scope} / {} {}", site.kind, site.name);
    if let Some(alias) = &site.alias {
        result.push_str(" as ");
        result.push_str(alias);
    }
    if !site.input.is_empty() {
        result.push(' ');
        result.push_str(&Blake3Digest::of(site.input.as_bytes()).to_hex());
    }
    result
}

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for (path, key) in &facts.logging_dependencies {
        out.push(Finding {
            rule: "R9.dependency",
            path: path.clone(),
            line: 1,
            test: false,
            subject: path.clone(),
            key: key.clone(),
            message: format!("direct logging dependency `{key}`"),
            hint: "depend on verona-log for diagnostics and verona-telemetry for subscriber setup"
                .into(),
            allowed: None,
        });
    }
    for site in &facts.logging {
        let (rule, problem, hint) = match site.route {
            Route::Native => ("R9.backend", "direct backend access", FIX),
            Route::Helper => (
                "R9.backend",
                "private logging helper",
                "use the public verona_log macros and keep generated helpers inside the facade",
            ),
            Route::Text => (
                "R9.backend",
                "text-only logging can skip scoped subscribers",
                "import explicit checked event and span macros from verona_log",
            ),
            Route::Checked if site.erased => (
                "~R9.review",
                "possible preformatting or secret extraction",
                "pass typed values directly and review their Loggable projections",
            ),
            Route::Other
                if site.kind == "method"
                    && (site.receiver.contains("span")
                        || site.receiver.contains("logger")
                        || site.receiver.contains("dispatch"))
                    && matches!(
                        site.name.as_str(),
                        "record" | "record_all" | "log" | "emit" | "event"
                    ) =>
            {
                (
                    "~R9.review",
                    "unresolved receiver",
                    "verify that this method is unrelated to backend dispatch, or use a typed late field",
                )
            }
            Route::Checked | Route::Other => continue,
        };
        out.push(Finding {
            rule,
            path: site.path.clone(),
            line: site.line,
            test: rule.starts_with('~') && site.test,
            subject: site.path.clone(),
            key: key(site),
            message: format!("{problem} in {} `{}`", site.kind, site.name),
            hint: hint.into(),
            allowed: None,
        });
    }
}
