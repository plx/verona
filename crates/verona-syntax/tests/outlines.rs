//! Structural outlines, grammar selection and lossless chunks (#149).
use verona_syntax::outline::{Language, Outline};

#[cfg(any(feature = "rust", feature = "python"))]
use proptest::prelude::*;
#[cfg(any(feature = "rust", feature = "python"))]
use std::num::NonZeroUsize;

#[test]
fn features_control_grammar_availability() {
    for (language, enabled) in [
        (Language::Rust, cfg!(feature = "rust")),
        (Language::Python, cfg!(feature = "python")),
    ] {
        match Outline::parse(language, "") {
            Ok(outline) => {
                assert!(enabled);
                assert_eq!(outline.symbols(), []);
                assert_eq!(
                    outline.chunks(std::num::NonZeroUsize::MIN),
                    Vec::<std::ops::Range<usize>>::new()
                );
            }
            Err(verona_syntax::outline::ParseError::Disabled(actual)) => {
                assert!(!enabled);
                assert_eq!(actual, language);
            }
            Err(error) => panic!("{error}"),
        }
    }
}

#[cfg(feature = "rust")]
#[test]
fn rust_outline_preserves_implementations_and_overlapping_names() {
    let src = include_str!("fixtures/outline.rs");
    let outline = Outline::parse(Language::Rust, src).unwrap();
    assert!(!outline.has_errors());
    let names: Vec<_> = outline
        .symbols()
        .iter()
        .map(|s| (s.name, s.parent))
        .collect();
    assert_eq!(
        names,
        [
            ("widgets", None),
            ("Panel", Some(0)),
            ("width", Some(1)),
            ("Mode", Some(0)),
            ("Active", Some(3)),
            ("Paused", Some(3)),
            ("Draw", Some(0)),
            ("draw", Some(6)),
            ("Panel", Some(0)),
            ("draw", Some(8)),
            ("MESSAGE", Some(9)),
            ("main", None),
        ]
    );
    assert_eq!(outline.symbol_map()["draw"], [7, 9]);
    assert_eq!(&*outline.symbols()[8].kind, "impl_item");
    assert_eq!(&src[outline.symbols()[7].range.clone()], "fn draw(&self);");
}

#[cfg(feature = "python")]
#[test]
fn python_outline_includes_decorated_async_and_nested_definitions() {
    let src = include_str!("fixtures/outline.py");
    let outline = Outline::parse(Language::Python, src).unwrap();
    assert!(!outline.has_errors());
    let names: Vec<_> = outline
        .symbols()
        .iter()
        .map(|s| (s.name, s.parent))
        .collect();
    assert_eq!(
        names,
        [
            ("Reader", None),
            ("read", Some(0)),
            ("decode", Some(1)),
            ("read", None),
        ]
    );
    assert!(
        src[outline.symbols()[1].range.clone()].starts_with("@classmethod\n    async def read")
    );
    assert_eq!(outline.symbol_map()["read"], [1, 3]);
}

#[cfg(feature = "rust")]
#[test]
fn smaller_declarations_and_oversized_tokens_stay_whole() {
    let src = "fn a() {}\nfn b() {}";
    let outline = Outline::parse(Language::Rust, src).unwrap();
    let chunks = outline.chunks(NonZeroUsize::new(10).unwrap());
    assert_eq!(
        chunks.iter().map(|r| &src[r.clone()]).collect::<Vec<_>>(),
        ["fn a() {}\n", "fn b() {}"]
    );
    let src = "const S: &str = \"🐈💤🐈💤\";";
    let outline = Outline::parse(Language::Rust, src).unwrap();
    let chunks = outline.chunks(NonZeroUsize::new(2).unwrap());
    assert!(chunks.iter().any(|r| &src[r.clone()] == "\"🐈💤🐈💤\""));
}

#[cfg(feature = "python")]
#[test]
fn incomplete_file_recovers_earlier_symbols() {
    let src = "def ready():\n    pass\n\ndef unfinished(";
    let outline = Outline::parse(Language::Python, src).unwrap();
    assert!(outline.has_errors());
    assert_eq!(outline.symbols()[0].name, "ready");
}

#[cfg(any(feature = "rust", feature = "python"))]
proptest! {
    #[test]
    fn chunks_cover_arbitrary_input_and_respect_symbol_ranges(
        fragments in prop::collection::vec(prop_oneof![
            Just("def café(π):\n  return 'π🐈'\n".to_owned()),
            Just("fn café() { const A: u8 = 1; }\n".to_owned()),
            Just("   \n\n # ".to_owned()),
            ".{0,18}",
        ], 0..24),
        limit in 1usize..150,
    ) {
        let source = fragments.concat();
        for language in [
            #[cfg(feature = "rust")] Language::Rust,
            #[cfg(feature = "python")] Language::Python,
        ] {
            let outline = Outline::parse(language, &source).unwrap();
            let chunks = outline.chunks(NonZeroUsize::new(limit).unwrap());
            let mut offset = 0;
            for chunk in chunks {
                prop_assert_eq!(chunk.start, offset);
                prop_assert!(chunk.end > chunk.start);
                prop_assert!(source.get(chunk.clone()).is_some());
                offset = chunk.end;
            }
            prop_assert_eq!(offset, source.len());
            for (index, symbol) in outline.symbols().iter().enumerate() {
                prop_assert_eq!(source.get(symbol.name_range.clone()), Some(symbol.name));
                prop_assert!(symbol.range.start <= symbol.name_range.start && symbol.name_range.end <= symbol.range.end);
                if let Some(parent) = symbol.parent {
                    prop_assert!(parent < index);
                    let range = &outline.symbols()[parent].range;
                    prop_assert!(range.start <= symbol.range.start && symbol.range.end <= range.end);
                }
            }
        }
    }
}
