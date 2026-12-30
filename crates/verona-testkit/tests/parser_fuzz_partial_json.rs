//! Run the partial JSON parser test (#194) separately so Cargo names it on early exit (#614).

use verona_provider::partial_json::PartialJson;

#[test]
#[expect(
    clippy::let_underscore_must_use,
    reason = "a snapshot has no expected value here, only that it returns"
)]
fn fuzz_partial_json() {
    bolero::check!().for_each(|input: &[u8]| {
        let source = String::from_utf8_lossy(input);
        let middle = source.floor_char_boundary(source.len() / 2);
        let (first, rest) = source.split_at(middle);
        let mut json = PartialJson::new();
        json.push(first);
        let _ = json.snapshot();
        json.push(rest);
        let _ = json.snapshot();
        assert_eq!(json.finish().ok(), serde_json::from_str(&source).ok());
    });
}
