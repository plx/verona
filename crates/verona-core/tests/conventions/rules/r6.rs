//! R6: encapsulation and secrets. #726 adds the measurement, and #727 the
//! enforced rules.
//!
//! In production code:
//!
//! - `R6.pub_field`: a tuple struct does not mark a field plain `pub`. A
//!   newtype keeps its field private, so that it can check its value and
//!   change its representation. The subject is the file, and the key is the
//!   struct's item-scoped name, such as `struct UnknownLinkKind`.
//! - `R6.secret`: a struct or enum that derives `Debug` has no field named
//!   for a secret ([`SECRET_FIELDS`], and their plurals but `tokens`) that
//!   holds a string ([`crate::rules::is_string`]) or a collection of
//!   strings, such as `Vec<String>`, `BTreeSet<String>` or a map with
//!   `String` values. A bare `token` is a secret, but `tokens` are LLM
//!   tokens here. The subject is the file, and the key is the field's
//!   item-scoped name, such as `struct Redactor.secrets`.
//!
//! Measured but not enforced:
//!
//! - `~R6.debug_name`: a struct or enum whose name contains `Secret`, `Key`
//!   or `Token` derives `Debug`. In the trial every hit was a false positive:
//!   "token" usually means an LLM token here, and "key" a map key. The
//!   subject is the file, and the key is the type's item-scoped name.

use std::collections::BTreeSet;

use crate::rules::{Finding, is_string};
use crate::scan::{Binding, Binds, Facts, Kind, Ty};

/// Words in a type name that may mean it holds a secret.
const SECRET_WORDS: &[&str] = &["Secret", "Key", "Token"];

/// Field names that hold a secret. Their plurals do too, except `tokens`.
pub(crate) const SECRET_FIELDS: &[&str] = &[
    "access_token",
    "api_key",
    "bearer_token",
    "client_secret",
    "id_token",
    "password",
    "private_key",
    "refresh_token",
    "secret",
    "token",
];

/// Collections whose last type argument is their element, or a map's
/// value.
const COLLECTIONS: &[&str] = &[
    "Vec", "VecDeque", "BTreeSet", "HashSet", "IndexSet", "BTreeMap", "HashMap", "IndexMap",
];

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    debug_name(facts, out);
    pub_field(facts, out);
    secret(facts, out);
}

fn debug_name(facts: &Facts, out: &mut Vec<Finding>) {
    for def in &facts.defs {
        if matches!(def.kind, Kind::Struct | Kind::Enum)
            && SECRET_WORDS.iter().any(|w| def.name.contains(w))
            && def.derives.iter().any(|d| d == "Debug")
        {
            out.push(Finding {
                rule: "~R6.debug_name",
                path: def.path.clone(),
                line: def.line,
                test: def.test,
                subject: def.path.clone(),
                key: def.key(),
                message: format!(
                    "`{}` has Secret, Key or Token in its name and derives Debug",
                    def.name
                ),
                hint:
                    "check whether it holds a secret; if it does, redact it in a hand-written Debug"
                        .to_owned(),
                allowed: None,
            });
        }
    }
}

/// Reports each tuple struct with a `pub` field once, at its first one. A
/// tuple variant's fields cannot be `pub`, so every such field is a
/// struct's.
fn pub_field(facts: &Facts, out: &mut Vec<Finding>) {
    let mut seen = BTreeSet::new();
    for binding in &facts.bindings {
        if binding.test || binding.binds != Binds::TupleField || !binding.public {
            continue;
        }
        if !seen.insert((&binding.path, &binding.scope)) {
            continue;
        }
        let item = binding.scope.rsplit("::").next().unwrap_or(&binding.scope);
        let name = item.strip_prefix("struct ").unwrap_or(item);
        out.push(Finding {
            rule: "R6.pub_field",
            path: binding.path.clone(),
            line: binding.line,
            test: false,
            subject: binding.path.clone(),
            key: binding.scope.clone(),
            message: format!(
                "tuple struct `{name}` exposes its field `pub {}`",
                binding.text
            ),
            hint: "make the field private, and add a constructor and an accessor".to_owned(),
            allowed: None,
        });
    }
}

fn secret(facts: &Facts, out: &mut Vec<Finding>) {
    for binding in &facts.bindings {
        if binding.test
            || binding.binds != Binds::Field
            || !binding.derives.iter().any(|d| d == "Debug")
            || !is_secret_name(&binding.name)
            || !holds_strings(&binding.ty)
        {
            continue;
        }
        out.push(secret_finding(binding));
    }
}

/// Whether a field's name says it holds a secret: a name on
/// [`SECRET_FIELDS`], or its plural other than `tokens`.
pub(crate) fn is_secret_name(name: &str) -> bool {
    SECRET_FIELDS.contains(&name)
        || name
            .strip_suffix('s')
            .is_some_and(|one| one != "token" && SECRET_FIELDS.contains(&one))
}

/// A string, or a collection, slice or array of strings, also inside
/// `Option`.
fn holds_strings(ty: &Ty) -> bool {
    let ty = ty.unwrap_option();
    if is_string(ty) {
        return true;
    }
    match ty {
        Ty::Path(name, args) if COLLECTIONS.contains(&name.as_str()) => {
            args.last().is_some_and(is_string)
        }
        Ty::Path(name, args) if matches!(name.as_str(), "Box" | "Arc" | "Rc") => {
            matches!(args.as_slice(), [Ty::Slice(inner)] if is_string(inner))
        }
        Ty::Slice(inner) => is_string(inner),
        Ty::Ref(inner) => matches!(&**inner, Ty::Slice(element) if is_string(element)),
        _ => false,
    }
}

fn secret_finding(binding: &Binding) -> Finding {
    Finding {
        rule: "R6.secret",
        path: binding.path.clone(),
        line: binding.line,
        test: false,
        subject: binding.path.clone(),
        key: binding.key(),
        message: format!(
            "`{}` derives Debug, which prints the secret in `{}: {}`",
            binding.scope, binding.name, binding.text
        ),
        hint: "hold it in ApiKey or Secret (GLOSSARY.md, Secrets), or write a Debug that \
               redacts it"
            .to_owned(),
        allowed: None,
    }
}

#[cfg(test)]
mod tests {
    use super::is_secret_name;
    use crate::rules::{Finding, assert_none, enforced_in, run};
    use crate::scan::Facts;

    fn shown(findings: &[Finding]) -> Vec<(&str, &str, &str)> {
        findings
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str()))
            .collect()
    }

    #[test]
    fn a_debug_type_named_for_a_token_is_measured_but_not_enforced() {
        let facts = Facts::from_sources(&[(
            "verona-tokens",
            "crates/verona-tokens/src/lib.rs",
            "#[derive(Debug)]\npub struct TokenCount(u64);\npub struct ApiKey(String);\n",
        )]);
        let found = run(&facts, None);
        let rules: Vec<(&str, &str, bool)> = found
            .iter()
            .map(|f| (f.rule, f.key.as_str(), f.enforced()))
            .collect();
        assert_eq!(rules, [("~R6.debug_name", "struct TokenCount", false)]);
    }

    #[test]
    fn a_tuple_struct_with_a_pub_field_is_reported_once() {
        let code = "pub struct UnixMillis(pub i64);\npub struct Pair(pub u8, pub u8);\nmod inner {\n    pub struct ContentSummary<'a>(pub &'a str);\n}\n";
        let found = enforced_in(&[("verona-a", "crates/verona-a/src/lib.rs", code)]);
        let file = "crates/verona-a/src/lib.rs";
        assert_eq!(
            shown(&found),
            [
                ("R6.pub_field", file, "struct UnixMillis"),
                ("R6.pub_field", file, "struct Pair"),
                ("R6.pub_field", file, "mod inner::struct ContentSummary"),
            ]
        );
        assert_eq!(
            found[0].message,
            "tuple struct `UnixMillis` exposes its field `pub i64`"
        );
    }

    #[test]
    fn a_tuple_struct_with_private_fields_is_not_reported() {
        let code = "pub struct UnixMillis(i64);\npub struct Scoped(pub(crate) String);\npub enum Event {\n    Run(String),\n}\n#[cfg(test)]\nmod tests {\n    pub struct Probe(pub String);\n}\n";
        assert_none(&enforced_in(&[(
            "verona-a",
            "crates/verona-a/src/lib.rs",
            code,
        )]));
    }

    #[test]
    fn a_debug_type_that_holds_a_secret_as_a_string_is_reported() {
        let code = "#[derive(Debug)]\nstruct Probe { api_key: String }\n#[derive(Clone, Debug, PartialEq)]\npub struct Redactor {\n    headers: BTreeSet<String>,\n    secrets: Vec<String>,\n}\n#[derive(Debug)]\npub enum Credentials {\n    Bearer { token: Option<Box<str>> },\n    Basic { passwords: HashMap<String, String> },\n}\n";
        let found = enforced_in(&[("verona-a", "crates/verona-a/src/lib.rs", code)]);
        let file = "crates/verona-a/src/lib.rs";
        assert_eq!(
            shown(&found),
            [
                ("R6.secret", file, "struct Probe.api_key"),
                ("R6.secret", file, "struct Redactor.secrets"),
                ("R6.secret", file, "enum Credentials::Bearer.token"),
                ("R6.secret", file, "enum Credentials::Basic.passwords"),
            ]
        );
        assert_eq!(
            found[0].message,
            "`struct Probe` derives Debug, which prints the secret in `api_key: String`"
        );
    }

    #[test]
    fn a_secret_in_its_type_or_outside_a_debug_type_is_not_reported() {
        let code = "#[derive(Debug)]\nstruct Probe { api_key: ApiKey, secrets: Vec<Secret>, tokens: Vec<String>, max_tokens: u64, key: String }\nstruct Record { api_key: String, secrets: Vec<String> }\nimpl std::fmt::Debug for Record {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(\"Record\") }\n}\nfn login(password: &str) {}\n#[cfg(test)]\nmod tests {\n    #[derive(Debug)]\n    struct Probe { api_key: String }\n}\n";
        assert_none(&enforced_in(&[(
            "verona-a",
            "crates/verona-a/src/lib.rs",
            code,
        )]));
    }

    #[test]
    fn secret_names_include_plurals_but_not_tokens() {
        for name in [
            "api_key",
            "api_keys",
            "secrets",
            "passwords",
            "token",
            "access_tokens",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "tokens",
            "max_tokens",
            "key",
            "keys",
            "secretary",
            "token_count",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }
}
