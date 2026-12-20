//! Parse events, plain-log records and spans (#1062, #1063).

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

fn span(tokens: TokenStream) -> Result<TokenStream> {
    (|input: ParseStream<'_>| super::span(&quote!(vl), input)).parse2(tokens)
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
        span(quote!(#level, "ok")).unwrap();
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
        rejected(span(quote!(#level, "bad")), "expected a fixed level");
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
        span(quote!(target: #name, WARN, #name)).unwrap();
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
        rejected(span(quote!(target: #target, WARN, "bad")), why);
        rejected(
            span(quote!(WARN, #target)),
            &why.replace("target", "span name"),
        );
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

#[test]
fn span_parents_are_optional_and_follow_the_target() {
    let contextual = span(quote!(TRACE, "child",)).unwrap().to_string();
    assert!(!contextual.contains("parent"));
    assert!(contextual.contains("module_path"));
    assert!(contextual.contains("check_target"));

    let root = span(quote!(parent: None, DEBUG, "session"))
        .unwrap()
        .to_string();
    assert!(root.contains(&quote!(::core::option::Option::None).to_string()));
    assert!(!root.contains("with_parent"));
    let explicit = span(quote!(target: "retry", parent: &work(), DEBUG, "wait"; attempt))
        .unwrap()
        .to_string();
    assert_eq!(explicit.matches("work").count(), 1);
    assert_eq!(explicit.matches("with_parent").count(), 1);
    assert!(explicit.contains("wrap_span"));
    assert!(!explicit.contains("late"));
    for body in [
        quote!(parent: None, target: "order", DEBUG, "wait"),
        quote!(parent: &work, parent: None, INFO, "wait"),
        quote!(name: "override", INFO, "wait"),
        quote!(INFO, parent: None, "wait"),
    ] {
        rejected(span(body), "metadata overrides");
    }
}

#[test]
fn explicit_parent_dispatch_covers_even_disabled_handles() {
    let tokens = span(quote!(parent: &work, INFO, "child"; count: u64)).unwrap();
    let block = syn::parse2::<syn::ExprBlock>(tokens).unwrap();
    let Some(syn::Stmt::Expr(syn::Expr::Call(call), None)) = block.block.stmts.last() else {
        panic!("the dispatcher must return the entire result");
    };
    let Some(syn::Expr::Closure(create)) = call.args.last() else {
        panic!("expected a creation closure");
    };
    let body = &create.body;
    let body = quote!(#body).to_string();
    assert!(body.contains("late"));
    assert!(body.contains("wrap_span"));
}

#[test]
fn initial_and_late_fields_share_one_key_space() {
    span(quote!(INFO, "result"; parent, r#type: String, outcome = status(), target: u64,)).unwrap();
    for (body, diagnostic) in [
        (quote!("wait", count: u64), "semicolon"),
        (quote!("wait";), "supply a field"),
        (quote!("wait"; key, r#key: u8), "duplicate field"),
        (quote!("wait"; key: u8, private!(r#key)), "duplicate field"),
        (quote!("wait"; id: u8, id: u16), "duplicate field"),
        (quote!("wait"; r#message: String), "is reserved"),
        (quote!("wait"; "name": u8), "explicit name"),
        (quote!("wait"; raw = ?name), "raw value adapters"),
        (quote!("wait"; raw: %String), "raw value adapters"),
    ] {
        rejected(span(quote!(INFO, #body)), diagnostic);
    }
}

#[test]
fn late_types_and_modifiers_are_checked_before_any_record_call() {
    span(
        quote!(DEBUG, "retry"; alias: T, data: &'a [u8], status: Result<u64, E>,
        id: sensitive!(UserId, correlate, "Link retries"), bytes: [u8; N],
        entry: fallback!(<T as Source>::Item, mask), label: public!(str, "Closed set"),
        code: [u8; 2 + N], table: [u8; { let _: Option<_> = Some(1); 3 }]),
    )
    .unwrap();
    for (ty, diagnostic) in [
        (quote!(_), "concrete late field type"),
        (quote!(impl Loggable), "concrete late field type"),
        (quote!(sensitive!(Vec<_>)), "concrete late field type"),
        (quote!([u8; _]), "concrete late field type"),
        (quote!([u8; (count!())]), "concrete late field type"),
        (quote!(Option<ty!()>), "concrete late field type"),
        (quote!(public!(str, "  ")), "nonblank"),
        (quote!(private!(str, mask, REASON)), "string literal"),
        (quote!(fallback!(u64)), "needs a strategy"),
        (quote!(private!(String, debug)), "use strategy"),
        (quote!(sensitive!(private!(String))), "do not nest"),
        (quote!(Option<public!(String)>), "do not nest"),
        (quote!(sensitive![String]), "parentheses"),
    ] {
        rejected(span(quote!(INFO, "result"; data: #ty)), diagnostic);
    }
}

#[test]
fn only_late_keys_get_empty_slots_and_projection_closures() {
    let tokens = span(quote!(INFO, "request";
        label = public!(read_mode(), "INITIAL_REASON"),
        count: u64, r#type: private!(String, mask, "LATE_REASON"),
        ready = is_ready(),
    ))
    .unwrap();
    let output = tokens.to_string();
    assert_eq!(output.matches("read_mode").count(), 1);
    assert_eq!(output.matches("is_ready").count(), 1);
    assert_eq!(output.matches("Empty").count(), 2);
    assert_eq!(output.matches("late").count(), 2);
    assert_eq!(output.matches("\"type\"").count(), 2);
    assert!(!output.contains("INITIAL_REASON"));
    assert!(!output.contains("LATE_REASON"));
}
