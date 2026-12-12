//! Run the SSE parser test (#194) separately so Cargo names it on early exit (#614).

use verona_provider::sse::SseParser;

#[test]
fn fuzz_sse() {
    bolero::check!().for_each(|input: &[u8]| {
        let width = usize::from(input.first().copied().unwrap_or(0)) + 1;
        let mut whole = SseParser::new();
        let expected: Vec<_> = whole.feed(input).collect();
        let mut partial = SseParser::new();
        let mut actual = Vec::new();
        for chunk in input.chunks(width) {
            actual.extend(partial.feed(chunk));
        }
        assert_eq!(partial.finish(), whole.finish());
        assert_eq!(partial.last_event_id(), whole.last_event_id());
        assert_eq!(partial.retry(), whole.retry());
        assert_eq!(actual, expected);
    });
}
