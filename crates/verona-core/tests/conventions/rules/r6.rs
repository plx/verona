//! R6: encapsulation and secrets. #726 adds only the measurement below;
//! #727 adds the enforced R6 rules to this module.
//!
//! Measured but not enforced:
//!
//! - `~R6.debug_name`: a struct or enum whose name contains `Secret`, `Key`
//!   or `Token` derives `Debug`. In the trial every hit was a false positive:
//!   "token" usually means an LLM token here, and "key" a map key. The
//!   subject is the file, and the key is the type's item-scoped name.

use crate::rules::Finding;
use crate::scan::{Facts, Kind};

/// Words in a type name that may mean it holds a secret.
const SECRET_WORDS: &[&str] = &["Secret", "Key", "Token"];

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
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

#[cfg(test)]
mod tests {
    use crate::rules::run;
    use crate::scan::Facts;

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
}
