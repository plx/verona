//! Parse both facade prefixes and the plain-log entry point (#1062).

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Result,
    parse::{ParseStream, Parser},
};

fn event(tokens: TokenStream) -> Result<TokenStream> {
    (|input: ParseStream<'_>| super::event(&quote!(vl), input)).parse2(tokens)
}

fn log(tokens: TokenStream) -> Result<TokenStream> {
    (|input: ParseStream<'_>| super::log(&quote!(vl), input)).parse2(tokens)
}

fn rejected(result: Result<TokenStream>, diagnostic: &str) {
    let error = result.unwrap_err();
    assert!(error.to_string().contains(diagnostic), "{error}");
}

#[test]
fn level_tokens_are_fixed_and_the_facade_selects_the_prefix() {
    for level in [
        quote!(TRACE),
        quote!(DEBUG),
        quote!(INFO),
        quote!(WARN),
        quote!(ERROR),
    ] {
        event(quote!(@ #level "ok")).unwrap();
        event(quote!(, #level, "ok")).unwrap();
        log(quote!(#level, "ok")).unwrap();
    }
    for level in [
        quote!(warn),
        quote!(level()),
        quote!(Level::INFO),
        quote!("INFO"),
        quote!(@ WARN),
    ] {
        rejected(event(quote!(, #level, "bad")), "expected a fixed level");
        rejected(log(quote!(#level, "bad")), "expected a fixed level");
    }
    rejected(event(quote!(@ INFO WARN, "bad")), "message template");
}

#[test]
fn targets_are_one_printable_literal_on_every_surface() {
    for name in [
        quote!(r#"réseau::音 ' " \"#),
        quote!("re\u{301}seau"),
        quote!("हिन्दी"),
    ] {
        event(quote!(@ WARN target: #name, "ok")).unwrap();
        event(quote!(, target: #name, WARN, "ok")).unwrap();
        log(quote!(target: #name, WARN, "ok")).unwrap();
    }
    for (target, why) in [
        (quote!(name), "string literal"),
        (quote!(("group")), "string literal"),
        (quote!(concat!("x", "y")), "string literal"),
        (quote!("   "), "nonblank target"),
        (quote!("x\n"), "control characters"),
        (quote!("x\u{2028}"), "control characters"),
        (quote!("x\u{2029}"), "control characters"),
        (quote!("x\u{202e}"), "control characters"),
        (quote!("x\u{200d}"), "control characters"),
        (quote!("x\u{feff}"), "control characters"),
    ] {
        rejected(event(quote!(@ WARN target: #target, "bad")), why);
        rejected(event(quote!(, target: #target, WARN, "bad")), why);
        rejected(log(quote!(target: #target, WARN, "bad")), why);
    }
}

#[test]
fn metadata_names_are_ordinary_fields_only() {
    event(quote!(@ INFO "ok"; name, level, parent, file, line, module_path, target)).unwrap();
    for tokens in [
        quote!(, parent: None, INFO, "bad"),
        quote!(, INFO, target: "late", "bad"),
        quote!(@ WARN target: "once", target: "twice", "bad"),
        quote!(@ DEBUG "bad", file: "other"),
        quote!(@ INFO "bad"; name: "other"),
    ] {
        rejected(event(tokens), "metadata overrides");
    }
    rejected(
        log(quote!(logger: other, INFO, "bad")),
        "metadata overrides",
    );
}

#[test]
fn field_names_are_unique_across_both_lists_after_unescaping() {
    event(quote!(@ DEBUG "{type}", r#type; label, r#match = transport::mode(),)).unwrap();
    for (tokens, why) in [
        (quote!("bad"; id, r#id = value), "duplicate field"),
        (
            quote!("{id}", id; sensitive!(r#id)),
            "already a message binding",
        ),
        (quote!("bad"; r#message = 1), "is reserved"),
        (quote!("bad"; "id" = 1), "explicit name"),
        (quote!("bad"; account.id = 1), "explicit name"),
        (quote!("bad"; value = %raw), "raw value adapters"),
        (quote!("bad"; ?raw), "raw value adapters"),
        (quote!("bad";), "supply a field"),
    ] {
        rejected(event(quote!(@ DEBUG #tokens)), why);
    }
    rejected(log(quote!(DEBUG, "bad"; key)), "log! is text-only");
}

#[test]
fn reasons_are_erased_before_either_backend_expands() {
    let binding = quote!("{mode}", public!(mode, "MESSAGE_REASON"));
    let event = event(quote!(@ INFO #binding; public!(label, "FIELD_REASON"))).unwrap();
    let record = log(quote!(INFO, #binding)).unwrap();
    for expansion in [event, record] {
        let output = expansion.to_string();
        assert!(!output.contains("MESSAGE_REASON"));
        assert!(!output.contains("FIELD_REASON"));
    }
}
