//! Query and replacement invariants for #183.

use super::*;
use proptest::prelude::*;

#[test]
fn capture_only_syntax_in_both_grammars() {
    for (language, source) in [
        (
            Language::Rust,
            "fn f() { let s = \"old(test)\"; old(α); /* old(test) */ }",
        ),
        (Language::Python, "s = 'old(test)'\nold(α) # old(test)\n"),
    ] {
        let query = Query::new(language, "old($A)").unwrap();
        let ranges = query.ranges(source).unwrap();
        assert_eq!(ranges.len(), 1, "{language:?}: {ranges:?}");
        assert_eq!(&source[ranges[0].clone()], "old(α)");
        let edits = query.plan(source, "new($A)", false, 1024).unwrap();
        assert_eq!(edits[0].range, ranges[0]);
        assert_eq!(edits[0].text, "new(α)");
    }
}

#[test]
fn variadic_captures_outermost_matches_and_explicit_failures() {
    let q = Query::new(Language::Python, "old($$$ARGS)").unwrap();
    let s = "old(old(1), 2)\nold(3)\n";
    assert!(matches!(
        q.plan(s, "new($$$ARGS)", false, 1024),
        Err(StructuralError::Ambiguous)
    ));
    let edits = q.plan(s, "new($$$ARGS)", true, 1024).unwrap();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0].text, "new(old(1), 2)");
    assert_eq!(edits[1].text, "new(3)");
    assert!(matches!(
        q.plan(s, "new($Y)", true, 1024),
        Err(StructuralError::Unbound)
    ));
    assert!(matches!(
        q.plan(s, "new(", true, 1024),
        Err(StructuralError::Syntax)
    ));
    assert!(matches!(
        q.plan(s, "new($$$ARGS)", true, 5),
        Err(StructuralError::Limit)
    ));
    assert!(matches!(
        q.plan("old(1)\nif", "new($$$ARGS)", true, 1024),
        Err(StructuralError::Syntax)
    ));
    assert!(matches!(
        q.plan("another(1)", "x", true, 1024),
        Err(StructuralError::NoMatch)
    ));
    assert!(Query::new(Language::Python, "").is_err());
}

#[test]
fn mismatched_capture_shapes_never_erase_arguments() {
    let single = Query::new(Language::Python, "old($V)").unwrap();
    let list = Query::new(Language::Python, "old($$$V)").unwrap();
    assert!(matches!(
        single.plan("old(1)", "new($$$V)", false, 256),
        Err(StructuralError::Unbound)
    ));
    assert!(matches!(
        list.plan("old(1,2)", "new($V)", false, 256),
        Err(StructuralError::Unbound)
    ));
    let empty = list.plan("old()", "new($$$V)", false, 256).unwrap();
    assert_eq!(empty[0].text, "new()");
    assert!(matches!(
        single.plan("old(1234)", "new($V, $V, $V)", false, 10),
        Err(StructuralError::Limit)
    ));
}

#[test]
fn literal_unicode_identifiers_are_not_wildcards_and_deep_patterns_fail() {
    let query = Query::new(Language::Python, "µA($X)").unwrap();
    let source = "old(1)\nµA(2)\n";
    let ranges = query.ranges(source).unwrap();
    assert_eq!(ranges.len(), 1);
    assert_eq!(&source[ranges[0].clone()], "µA(2)");
    let nested = format!("{}1{}", "a(".repeat(170), ")".repeat(170));
    let error = Query::new(Language::Python, &nested).unwrap_err();
    assert_eq!(
        error.to_string(),
        "could not parse the structural pattern: pattern nesting exceeds 128"
    );
}

#[test]
fn a_refused_pattern_says_whether_it_is_a_lone_sequence_or_several_nodes() {
    for language in [Language::Rust, Language::Python] {
        assert!(matches!(
            Query::new(language, "$$$ARGS"),
            Err(StructuralError::LoneSequence)
        ));
        for several in ["", "a; b"] {
            assert!(matches!(
                Query::new(language, several),
                Err(StructuralError::Pattern)
            ));
        }
    }
}

proptest! {
    #[test]
    fn byte_ranges_slice_the_original_text_and_never_overlap(values in proptest::collection::vec(0_u16..9000,1..28)) {
        use std::fmt::Write as _;
        let mut input=String::new();
        for n in &values {
            writeln!(input, "α = old({n}) # old(1)").unwrap();
        }
        let query=Query::new(Language::Python,"old($N)").unwrap();
        let edits=query.plan(&input,"next($N)",true,65_536).unwrap();
        prop_assert_eq!(edits.len(),values.len());
        let mut end=0;
        for (edit,n) in edits.iter().zip(values){
            prop_assert!(edit.range.start>=end);
            prop_assert_eq!(&input[edit.range.clone()],format!("old({n})"));
            prop_assert_eq!(&edit.text,&format!("next({n})"));
            end=edit.range.end;
        }
    }
}
