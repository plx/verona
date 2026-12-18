//! R8: an error's message leaves out its source (#739).
//!
//! In production code:
//!
//! - `R8.source`: the `#[error("..")]` message of a struct or enum variant
//!   whose type derives `Error` does not interpolate the field that
//!   thiserror's `source()` returns: the first field marked `#[source]` or
//!   `#[from]`, otherwise a field named `source`. The message refers to it by
//!   name, such as `{source}` or `{source:#}`, or by index, such as `{0}`.
//!   Whoever shows the error with its causes, such as anyhow's `{:#}` or
//!   `verona_types::error::ErrorChain`, prints that field's message again.
//!   The subject is the file, and the key is the struct's or variant's
//!   item-scoped name, such as `enum ConfigError::Io`.
//!
//! The rule reads only the format string. It ignores `#[error(transparent)]`,
//! which forwards both the message and `source()`, an explicit argument
//! such as `#[error("{}", .source)]`, and a `{name}` that means a named
//! argument rather than a field.

use crate::rules::Finding;
use crate::scan::Facts;

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for message in &facts.error_messages {
        if message.test {
            continue;
        }
        let Some(source) = &message.source else {
            continue;
        };
        if !interpolated(&message.format, &message.named_args).contains(&source.as_str()) {
            continue;
        }
        out.push(Finding {
            rule: "R8.source",
            path: message.path.clone(),
            line: message.line,
            test: false,
            subject: message.path.clone(),
            key: message.key.clone(),
            message: format!(
                "the message of `{}` interpolates the field `{source}`, which `source()` also \
                 returns, so the cause shows twice when the error is printed with its causes",
                message.key
            ),
            hint: "leave the source out of the message, which describes only its own layer; a \
                   wrapper that adds nothing uses #[error(transparent)]"
                .to_owned(),
            allowed: None,
        });
    }
}

/// The fields that a thiserror format string interpolates: each `{name}` or
/// `{index}`, with or without a format spec, as thiserror reads it. `{{` is
/// a literal brace, and a name in `named_args` means that argument, not a
/// field.
fn interpolated<'a>(format: &'a str, named_args: &[String]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = format;
    while let Some(brace) = rest.find('{') {
        rest = &rest[brace + 1..];
        if let Some(after) = rest.strip_prefix('{') {
            rest = after;
            continue;
        }
        let end = match rest.chars().next() {
            Some('0'..='9') => rest.find(|c: char| !c.is_ascii_digit()),
            Some('a'..='z' | 'A'..='Z' | '_') if !rest.starts_with("r#") => {
                rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))
            }
            _ => continue,
        };
        let name = &rest[..end.unwrap_or(rest.len())];
        if !named_args.iter().any(|arg| arg == name) {
            out.push(name);
        }
        rest = &rest[name.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::interpolated;
    use crate::rules::{Finding, assert_none, enforced_in};

    const FILE: &str = "crates/verona-a/src/lib.rs";

    fn shown(findings: &[Finding]) -> Vec<(&str, &str, &str, usize)> {
        findings
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str(), f.line))
            .collect()
    }

    #[test]
    fn a_message_that_prints_its_source_by_name_is_reported() {
        let code = "#[derive(Debug, thiserror::Error)]\npub enum ConfigError {\n    #[error(\"could not read {}: {source}\", path.display())]\n    Io { path: PathBuf, source: std::io::Error },\n    #[error(\"bad template: {cause:#}\")]\n    Template {\n        #[source]\n        cause: minijinja::Error,\n    },\n}\n";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            shown(&found),
            [
                ("R8.source", FILE, "enum ConfigError::Io", 3),
                ("R8.source", FILE, "enum ConfigError::Template", 5),
            ]
        );
        assert_eq!(
            found[0].message,
            "the message of `enum ConfigError::Io` interpolates the field `source`, which \
             `source()` also returns, so the cause shows twice when the error is printed with \
             its causes"
        );
    }

    #[test]
    fn a_message_that_prints_its_source_by_index_is_reported() {
        let code = "mod inner {\n    #[derive(Debug, Error)]\n    #[error(\"cannot parse the event: {0}\")]\n    pub struct ParseError(#[from] serde_json::Error);\n}\n#[derive(Debug, Error)]\npub enum StoreError {\n    #[error(\"object store: {0:?}\")]\n    Objects(#[from] ObjectError),\n    #[error(\"{0} failed: {1}\")]\n    Pair(String, #[source] std::io::Error),\n}\n";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            shown(&found),
            [
                ("R8.source", FILE, "mod inner::struct ParseError", 3),
                ("R8.source", FILE, "enum StoreError::Objects", 8),
                ("R8.source", FILE, "enum StoreError::Pair", 10),
            ]
        );
    }

    #[test]
    fn a_variant_without_a_message_has_the_enums() {
        let code = "#[derive(Debug, Error)]\n#[error(\"request failed: {source}\")]\npub enum RequestError {\n    Send { source: std::io::Error },\n    #[error(\"request timed out\")]\n    Timeout { source: std::io::Error },\n}\n";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            shown(&found),
            [("R8.source", FILE, "enum RequestError::Send", 2)]
        );
    }

    #[test]
    fn transparent_and_messages_without_their_source_are_not_reported() {
        let code = "#[derive(Debug, Error)]\npub enum CoreError {\n    #[error(transparent)]\n    Store(#[from] StoreError),\n    #[error(\"could not read {}\", path.display())]\n    Io { path: PathBuf, source: std::io::Error },\n    #[error(\"{{source}} is escaped\")]\n    Escaped { source: std::io::Error },\n    #[error(\"failed: {source}\", source = cause.kind())]\n    Named { #[source] cause: std::io::Error },\n    #[error(\"{source}\")]\n    NotTheSource(#[source] std::io::Error),\n    #[error(\"{0}: {source}\")]\n    Plain(String),\n}\n#[derive(Debug)]\n#[error(\"not thiserror: {source}\")]\npub struct Other { source: std::io::Error }\n#[cfg(test)]\nmod tests {\n    #[derive(Debug, Error)]\n    #[error(\"probe: {0}\")]\n    struct Probe(#[from] std::io::Error);\n}\n";
        assert_none(&enforced_in(&[("verona-a", FILE, code)]));
    }

    #[test]
    fn the_format_string_is_read_as_thiserror_reads_it() {
        let named = ["x".to_owned()];
        assert_eq!(
            interpolated(
                "{} {source} {0:?} {{escaped}} {x} {r#type} {_1:#} {",
                &named
            ),
            ["source", "0", "_1"]
        );
        assert_eq!(interpolated("no fields", &[]), Vec::<&str>::new());
    }
}
