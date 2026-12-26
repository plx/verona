//! Domain rules for the built-in web fetch tool (#177).
//!
//! The matcher and the transport parse the same URL. The model supplies no
//! separate host field that could disagree with the actual destination.

use serde_json::Value;
use url::{Host, Url};
use verona_types::BuiltinTool;

/// Parse the HTTP(S) destination checked by the permission engine. Embedded
/// credentials are never sent, and fragments have no part in an HTTP request.
#[must_use]
pub fn destination(args: &Value) -> Option<Url> {
    let value = args.get("url")?.as_str()?;
    if !valid_url_text(value) {
        return None;
    }
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !valid_host(url.host_str()?)
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

/// Check raw web URL length and controls before parsing normalizes the text.
/// Both fetch arguments and configured search endpoints use these limits.
#[must_use]
pub fn valid_url_text(value: &str) -> bool {
    value.chars().count() <= 8192 && !value.chars().any(char::is_control)
}

/// Check a normalized web host for wildcards and empty labels.
#[must_use]
pub fn valid_host(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    !name.is_empty() && !name.contains('*') && !name.starts_with('.') && !name.contains("..")
}

pub(crate) fn host(args: &Value) -> Option<String> {
    Some(
        destination(args)?
            .host_str()?
            .trim_end_matches('.')
            .to_owned(),
    )
}

#[derive(Clone, Debug)]
pub(crate) struct Pattern {
    host: String,
    subdomains: bool,
}

impl Pattern {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let subdomains = raw.starts_with("*.");
        let name = raw.strip_prefix("*.").unwrap_or(raw);
        let normalized = Host::parse(name).ok()?;
        if subdomains && !matches!(normalized, Host::Domain(_)) {
            return None;
        }
        let host = normalized.to_string().trim_end_matches('.').to_owned();
        valid_host(&host).then_some(Self { host, subdomains })
    }

    pub(crate) fn matches(&self, tool: &str, args: &Value) -> bool {
        if tool != BuiltinTool::WebFetch.name() {
            return false;
        }
        let Some(name) = host(args) else {
            return false;
        };
        if self.subdomains {
            name.strip_suffix(&self.host)
                .is_some_and(|prefix| prefix.ends_with('.'))
        } else {
            name == self.host
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        approval::suggest_rule,
        matcher::{Matcher, PathBases, ToolInfo},
        rule::{ArgPattern, Effect, Layer, Rule, RuleSet, ToolSelector},
    };
    use proptest::prelude::*;
    use serde_json::json;
    use verona_types::PermissionMode;

    #[test]
    fn domains_compare_normalized_hosts_independently_of_ports_and_paths() {
        let pattern = |s| Pattern::parse(s).expect("domain rule");
        for (domain, url) in [
            ("EXAMPLE.org.", "https://Example.Org:4833/anything"),
            ("bücher.example", "http://xn--bcher-kva.example./"),
            ("127.0.0.1", "http://127.1/"),
            ("[::1]", "https://[0:0:0:0:0:0:0:1]/"),
        ] {
            let args = json!({"url":url,"domain":"ignored.example"});
            assert!(pattern(domain).matches(BuiltinTool::WebFetch.name(), &args));
            assert!(!pattern(domain).matches("other_tool", &args));
        }
        for value in [
            "",
            "*",
            "https://example.org",
            "*example.org",
            "*.127.0.0.1",
        ] {
            assert!(Pattern::parse(value).is_none(), "{value}");
        }
    }

    #[test]
    fn remembering_a_fetch_cannot_grant_an_unrelated_host() {
        let tool = ToolInfo::new(BuiltinTool::WebFetch.name());
        let args = json!({"url":"https://Docs.Example.org./book"});
        let matcher = Matcher::new(&RuleSet::new(), PathBases::default()).expect("matcher");
        let decision = matcher.decide(&tool, &args, PermissionMode::Default);
        let rule = suggest_rule(&matcher, &tool, &args, &decision).expect("scoped grant");
        assert_eq!(rule.args, [ArgPattern::Domain("docs.example.org".into())]);
        let rules = RuleSet::new().with(Layer::Session, rule).with(
            Layer::User,
            Rule::deny(ToolSelector::name(BuiltinTool::WebFetch.name()))
                .with_arg(ArgPattern::Domain("*.example.org".into())),
        );
        let matcher = Matcher::new(&rules, PathBases::default()).expect("matcher");
        assert_eq!(
            matcher.decide(&tool, &args, PermissionMode::Bypass).effect,
            Effect::Deny
        );
        assert_eq!(
            matcher
                .decide(
                    &tool,
                    &json!({"url":"https://other.org/docs.example.org"}),
                    PermissionMode::Default
                )
                .effect,
            Effect::Ask
        );
    }

    proptest! {
        #[test]
        fn subdomains_require_an_actual_label_boundary(label in "[a-z]{1,20}") {
            let rule = Pattern::parse("*.example.org").expect("subdomain");
            for (name, expected) in [
                (format!("{label}.example.org"), true),
                (format!("a.{label}.example.org."), true),
                (format!("{label}example.org"), false),
                (format!("example.org.{label}"), false),
                ("example.org".to_owned(), false),
            ] {
                prop_assert_eq!(rule.matches(BuiltinTool::WebFetch.name(), &json!({"url":format!("https://{name}/")})), expected);
            }
        }
    }
}
