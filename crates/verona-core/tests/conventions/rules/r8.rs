//! R8: an error's message leaves out the errors it holds (#739, #1185).
//!
//! In production code, the `#[error("..")]` message of a struct or enum
//! variant whose type derives `Error` does not interpolate:
//!
//! - `R8.source`: the field that thiserror's `source()` returns: the first
//!   field marked `#[source]` or `#[from]`, otherwise a field named
//!   `source`. Whoever shows the error with its causes, such as anyhow's
//!   `{:#}` or `verona_types::error::ErrorChain`, prints that field's
//!   message again.
//! - `R8.cause`: any other field whose type is an error. `source()` does not
//!   return it, so nothing that walks the causes sees it, and the message
//!   leaves out its own causes.
//!
//! The message refers to a field by name, such as `{source}` or
//! `{source:#}`, or by index, such as `{0}`. The subject is the file, and
//! the key is the struct's or variant's item-scoped name, such as
//! `enum ConfigError::Io`.
//!
//! # What counts as an error
//!
//! `R8.cause` sees a type only as it is written, by the last segment of its
//! path. It counts these as errors:
//!
//! - a type with the name of a production struct or enum in this workspace
//!   that derives `Error` or implements it by hand, such as
//!   `InvocationFailure`;
//! - a type named `Error`, such as `std::io::Error`, or with a name that
//!   ends in `Error`, unless the workspace has a struct or enum of that
//!   name and none of them is an error, such as `HttpStatusError`;
//! - a trait object of `Error`;
//! - any of these behind a reference or in an `Option`, `Box`, `Arc` or
//!   `Rc`.
//!
//! # Limits
//!
//! `R8.cause` does not see an error behind a type parameter, a type alias
//! or a dependency's type that has another kind of name. It leaves a
//! collection such as `Vec<ProtocolError>` alone, because `source()` returns
//! one error. It does not resolve paths, so two types with one name are
//! errors if either is.
//!
//! Neither rule sees an error that a string field holds as text, or reads a
//! `Display` written by hand. Both read only the format string. They ignore
//! `#[error(transparent)]`, which forwards both the message and `source()`,
//! an explicit argument such as `#[error("{}", .source)]` or
//! `#[error("{}", ErrorChain::new(cause))]`, and a `{name}` that means a
//! named argument rather than a field.

use std::collections::BTreeSet;

use crate::rules::Finding;
use crate::scan::{ErrorMessage, Facts, Kind, Ty};

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    let types = Types::new(facts);
    for message in facts.error_messages.iter().filter(|m| !m.test) {
        let shown = interpolated(&message.format, &message.named_args);
        for (field, ty) in &message.fields {
            if !shown.contains(&field.as_str()) {
                continue;
            }
            if message.source.as_ref() == Some(field) {
                out.push(source_finding(message, field));
            } else if types.is_error(ty) {
                out.push(cause_finding(message, field));
            }
        }
    }
}

/// The names of the workspace's production structs and enums.
struct Types<'a> {
    /// Those that derive `Error` or implement it by hand.
    errors: BTreeSet<&'a str>,
    /// All of them.
    defined: BTreeSet<&'a str>,
}

impl<'a> Types<'a> {
    fn new(facts: &'a Facts) -> Self {
        let defs = || {
            facts
                .defs
                .iter()
                .filter(|d| !d.test && matches!(d.kind, Kind::Struct | Kind::Enum))
        };
        let derived = defs()
            .filter(|d| d.derives.iter().any(|name| name == "Error"))
            .map(|d| d.name.as_str());
        let by_hand = facts
            .error_impls
            .iter()
            .filter(|i| !i.test)
            .map(|i| i.name.as_str());
        Self {
            errors: derived.chain(by_hand).collect(),
            defined: defs().map(|d| d.name.as_str()).collect(),
        }
    }

    /// Whether a type is an error, as far as its spelling tells. See the
    /// module docs.
    fn is_error(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Path(name, args) if matches!(name.as_str(), "Option" | "Box" | "Arc" | "Rc") => {
                matches!(args.as_slice(), [inner] if self.is_error(inner))
            }
            Ty::Path(name, _) => {
                let name = name.as_str();
                name == "Error"
                    || self.errors.contains(name)
                    || (name.ends_with("Error") && !self.defined.contains(name))
            }
            Ty::Ref(inner) => self.is_error(inner),
            Ty::Dyn(bounds) => bounds.iter().any(|bound| bound.is("Error")),
            Ty::Slice(_) | Ty::Impl(_) | Ty::Other => false,
        }
    }
}

fn source_finding(message: &ErrorMessage, field: &str) -> Finding {
    Finding {
        rule: "R8.source",
        path: message.path.clone(),
        line: message.line,
        test: false,
        subject: message.path.clone(),
        key: message.key.clone(),
        message: format!(
            "the message of `{}` interpolates the field `{field}`, which `source()` also \
             returns, so the cause shows twice when the error is printed with its causes",
            message.key
        ),
        hint: "leave the source out of the message, which describes only its own layer; a \
               wrapper that adds nothing uses #[error(transparent)]"
            .to_owned(),
        allowed: None,
    }
}

fn cause_finding(message: &ErrorMessage, field: &str) -> Finding {
    Finding {
        rule: "R8.cause",
        path: message.path.clone(),
        line: message.line,
        test: false,
        subject: message.path.clone(),
        key: message.key.clone(),
        message: format!(
            "the message of `{}` interpolates the field `{field}`, which holds an error that \
             `source()` does not return, so its own causes are lost",
            message.key
        ),
        hint: "mark the field #[source] and leave it out of the message, and show the error \
               with its causes where it becomes text; a wrapper that adds nothing uses \
               #[error(transparent)]"
            .to_owned(),
        allowed: None,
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
    fn a_message_that_prints_an_error_other_than_its_source_is_reported() {
        let code = r#"
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error("entry {entry} could not be materialized: {error}")]
    Materialize { entry: EntryId, error: MaterializeError },
    #[error("could not lock the budget: {0}")]
    Lock(std::io::Error),
    #[error("{first} and {first:?}, then {second}")]
    Both { first: io::Error, #[source] second: fmt::Error },
}
"#;
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            shown(&found),
            [
                ("R8.cause", FILE, "enum PrepareError::Materialize", 4),
                ("R8.cause", FILE, "enum PrepareError::Lock", 6),
                ("R8.cause", FILE, "enum PrepareError::Both", 8),
                ("R8.source", FILE, "enum PrepareError::Both", 8),
            ]
        );
        assert_eq!(
            found[0].message,
            "the message of `enum PrepareError::Materialize` interpolates the field `error`, \
             which holds an error that `source()` does not return, so its own causes are lost"
        );
    }

    /// The enforced findings for a struct whose message prints a field of
    /// type `ty`. `definitions` go in another crate.
    fn holding(ty: &str, definitions: &str) -> Vec<Finding> {
        let code = format!(
            "#[derive(Debug, Error)]\n#[error(\"failed: {{0:?}}\")]\npub struct Failed({ty});\n"
        );
        enforced_in(&[
            ("verona-a", FILE, &code),
            ("verona-b", "crates/verona-b/src/lib.rs", definitions),
        ])
    }

    #[test]
    fn a_type_that_is_spelled_as_an_error_is_one() {
        for ty in [
            "MaterializeError",
            "serde_json::Error",
            "Box<ProviderError>",
            "Option<Arc<io::Error>>",
            "&'static ParseError",
            "Rc<Error<Rule>>",
            "Box<dyn std::error::Error + Send + Sync>",
        ] {
            let found = holding(ty, "");
            assert_eq!(
                shown(&found),
                [("R8.cause", FILE, "struct Failed", 2)],
                "{ty}"
            );
        }
        for ty in [
            "String",
            "io::ErrorKind",
            "Vec<ProtocolError>",
            "[ProtocolError; 2]",
            "Box<dyn Fn() -> Error>",
            "Result<Item, Error>",
            "PhantomData<Error>",
        ] {
            assert_none(&holding(ty, ""));
        }
    }

    #[test]
    fn a_workspace_definition_says_whether_its_name_is_an_error() {
        let cause = [("R8.cause", FILE, "struct Failed", 2)];
        let derived = "#[derive(Debug, thiserror::Error)]\npub enum Corruption {}\n";
        assert_eq!(shown(&holding("Corruption", derived)), cause);
        let by_hand = "pub struct Corruption;\nimpl std::error::Error for Corruption {}\n";
        assert_eq!(shown(&holding("Corruption", by_hand)), cause);
        // Only production definitions count.
        for test in [derived, by_hand] {
            let test = format!("#[cfg(test)]\nmod tests {{\n{test}}}\n");
            assert_none(&holding("Corruption", &test));
        }
        assert_none(&holding("Corruption", "pub struct Corruption;\n"));

        // `StatusError` is a response, although its name ends in `Error`.
        let response = "#[derive(Debug)]\npub struct StatusError { body: String }\n";
        assert_none(&holding("Box<StatusError>", response));
        let both = format!("{response}mod other {{\n#[derive(Error)]\nstruct StatusError;\n}}\n");
        assert_eq!(shown(&holding("Box<StatusError>", &both)), cause);
        // `Error` is too common a name for one definition to decide.
        assert_eq!(
            shown(&holding("io::Error", "pub struct Error { code: i64 }\n")),
            cause
        );
    }

    #[test]
    fn a_field_that_the_message_leaves_out_is_not_reported() {
        let code = r#"
#[derive(Debug, Error)]
pub enum LoadError {
    #[error("entry {entry} could not be loaded")]
    Entry { entry: EntryId, #[source] error: ReadError },
    #[error(transparent)]
    Read(ReadError),
    #[error("{error}", error = kind(error))]
    Argument { error: ReadError },
    #[cfg(test)]
    #[error("probe: {0}")]
    Probe(ReadError),
}
"#;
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
