//! Run the patch parser test (#194) separately so Cargo names it on early exit (#614).

use verona_tools_patch::Patch;

#[test]
fn fuzz_patch() {
    bolero::check!().for_each(|input: &[u8]| {
        let text = String::from_utf8_lossy(input);
        // Exercise hunk parsing even before the fuzzer learns the delimiters.
        let wrapped = format!("*** Begin Patch\n*** Update File: example\n{text}\n*** End Patch");
        for source in [text.as_ref(), &wrapped] {
            if let Ok(patch) = Patch::parse(source) {
                assert!(Patch::parse(patch.as_str()).is_ok());
            }
        }
    });
}
