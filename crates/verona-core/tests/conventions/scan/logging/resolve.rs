//! Classify written logging paths and local aliases before expansion (#1067).
//!
//! Every import and re-export is checked at the source. Even when a second
//! module calls a wrapper indirectly, its definition and imports are visible.
//! Unknown receiver types belong to Clippy, which sees resolved definitions.

use std::collections::{BTreeMap, BTreeSet};

use super::{Site, diagnostic_macro};

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Route {
    Other,
    Checked,
    Text,
    Helper,
    Native,
}

fn root(name: &str) -> Route {
    match name {
        "verona_log" => Route::Checked,
        "verona_log_macros" | "__private" => Route::Helper,
        "tracing"
        | "tracing_core"
        | "tracing_attributes"
        | "tracing_subscriber"
        | "tracing_log"
        | "log"
        | "opentelemetry"
        | "opentelemetry_http"
        | "opentelemetry_sdk"
        | "opentelemetry_otlp"
        | "tracing_opentelemetry" => Route::Native,
        _ => Route::Other,
    }
}

pub(super) fn known_root(name: &str) -> bool {
    root(name) != Route::Other
}

#[derive(Default)]
struct Imports<'a> {
    names: BTreeMap<(&'a str, &'a str), Route>,
    native_globs: BTreeSet<&'a str>,
    modules: BTreeSet<&'a str>,
    possible_log: BTreeSet<&'a str>,
}

fn enclosing(scope: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(scope), |s| {
        (!s.is_empty()).then(|| s.rsplit_once("::").map_or("", |(outer, _)| outer))
    })
}

impl<'a> Imports<'a> {
    fn resolve(&self, scope: &str, name: &str) -> Route {
        let mut parts = name.split("::");
        if parts
            .clone()
            .any(|p| matches!(p, "__private" | "verona_log_macros"))
        {
            return Route::Helper;
        }
        let first = parts.next().unwrap_or_default();
        // Native roots take precedence even when an alias is in scope.
        let mut route = root(first);
        if route == Route::Other {
            let mut part = first;
            let mut current = scope;
            while matches!(part, "crate" | "super" | "self") {
                if part == "crate" {
                    current = "";
                }
                if part == "super" {
                    current = current.rsplit_once("::").map_or("", |(s, _)| s);
                }
                let Some(next) = parts.next() else {
                    return Route::Other;
                };
                part = next;
            }
            route = enclosing(current)
                .find_map(|parent| self.names.get(&(parent, part)).copied())
                .unwrap_or(Route::Other);
            // Named re-exports through an inline module may rename the facade.
            if route == Route::Other && self.modules.contains(part) {
                let mut member = format!("mod {part}");
                for next in parts.by_ref() {
                    if let Some(resolved) = self.names.get(&(member.as_str(), next)) {
                        route = *resolved;
                        break;
                    }
                    member.push_str("::mod ");
                    member.push_str(next);
                }
            }
        }
        if route == Route::Checked && matches!(parts.next(), Some("log" | "*")) {
            return Route::Text;
        }
        route
    }

    /// Look through grouped uses, `self`, type aliases, re-exports and
    /// `extern crate` renames even when a use precedes the import.
    fn collect(sites: &'a [Site]) -> Self {
        let mut imports = Self::default();
        for site in sites {
            if let Some(module) = site.scope.strip_prefix("mod ") {
                imports
                    .modules
                    .insert(module.split("::").next().unwrap_or_default());
            }
        }
        loop {
            let mut changed = false;
            for site in sites.iter().filter(|s| {
                matches!(
                    s.kind,
                    "use" | "re-export" | "extern" | "macro_use" | "type"
                )
            }) {
                let path = site.name.strip_suffix("::self").unwrap_or(&site.name);
                let route = imports.resolve(&site.scope, path);
                // A Cargo alias or a re-export across files can hide the root.
                // `usage::log` may be a module. Only a macro invocation
                // through such an alias selects the plain logging route.
                if let Some(alias) = site.alias.as_deref()
                    && (path.ends_with("::log")
                        || imports
                            .possible_log
                            .contains(path.rsplit("::").next().unwrap_or_default()))
                {
                    changed |= imports.possible_log.insert(alias);
                }
                if route == Route::Other {
                    continue;
                }
                let leaf = path.rsplit("::").next().unwrap_or_default();
                if route == Route::Native && (leaf == "*" || site.kind == "macro_use") {
                    imports.native_globs.insert(&site.scope);
                }
                let local = site.alias.as_deref().unwrap_or(leaf);
                let key = (site.scope.as_str(), local);
                if !matches!(local, "_" | "*")
                    && imports.names.get(&key).is_none_or(|old| route > *old)
                {
                    imports.names.insert(key, route);
                    changed = true;
                }
            }
            if !changed {
                return imports;
            }
        }
    }

    fn classify(&self, site: &Site) -> Route {
        let name = site.name.as_str();
        match site.kind {
            "attribute" if name == "instrument" => Route::Native,
            "macro" if name == "log" => Route::Native,
            "path" | "call" if name == "log" => Route::Other,
            // These adapter helpers build the names and attributes themselves.
            // Their arguments never pass through the local checked macros.
            "call" if name == "start" && site.path == "crates/verona-telemetry/src/export.rs" => {
                Route::Native
            }
            "method"
                if matches!(
                    site.path.as_str(),
                    "crates/verona-telemetry/src/export.rs"
                        | "crates/verona-telemetry/src/export/fields.rs"
                ) && matches!(
                    name,
                    "span_builder"
                        | "start_with_context"
                        | "set_attribute"
                        | "set_attributes"
                        | "with_attributes"
                        | "set_status"
                        | "update_name"
                        | "add_event"
                        | "record_error"
                ) =>
            {
                Route::Native
            }
            // The checked setter is the one permanent raw field writer.
            "method" if name == "record" && site.path == "crates/verona-log/src/span.rs" => {
                Route::Native
            }
            "method" => Route::Other,
            _ => {
                let route = self.resolve(&site.scope, name);
                if site.kind == "macro" && route == Route::Other {
                    if name.ends_with("::log")
                        || self
                            .possible_log
                            .contains(name.rsplit("::").next().unwrap_or_default())
                    {
                        return Route::Text;
                    }
                    if diagnostic_macro(name)
                        && !matches!(name, "print" | "println" | "eprint" | "eprintln" | "dbg")
                        && enclosing(&site.scope).any(|scope| self.native_globs.contains(scope))
                    {
                        return Route::Native;
                    }
                }
                route
            }
        }
    }
}

pub(in crate::scan) fn retain_candidates(sites: &mut Vec<Site>) {
    let imports = Imports::collect(sites);
    let mut native = BTreeSet::new();
    let mut routes = Vec::with_capacity(sites.len());
    for site in sites.iter() {
        let mut route = imports.classify(site);
        let owner = site.scope.as_str();
        if site.kind == "binding"
            && let Some(local) = &site.alias
        {
            let binding = (owner, local.as_str());
            if route == Route::Native || native.contains(&(owner, site.name.as_str())) {
                native.insert(binding);
            } else {
                native.remove(&binding);
            }
        }
        if site.kind == "method" && native.contains(&(owner, site.receiver.as_str())) {
            route = Route::Native;
        }
        routes.push(route);
    }
    for (site, route) in sites.iter_mut().zip(routes) {
        site.route = route;
    }
    sites.retain(|site| {
        if matches!(site.kind, "binding" | "type") {
            return false;
        }
        if site.route != Route::Other {
            return true;
        }
        let mut parts = site.name.rsplit("::");
        let last = parts.next().unwrap_or_default();
        match site.kind {
            "method" => true,
            "attribute" => last == "instrument",
            "macro" => diagnostic_macro(last),
            "path" => parts.next().is_some_and(|name| match name {
                "Record" | "Span" | "KeyValue" | "SpanExporter" => true,
                "Event" => matches!(last, "new" | "new_child_of" | "dispatch" | "child_of"),
                _ => false,
            }),
            _ => false,
        }
    });
}
