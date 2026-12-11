//! Bounded fuzz targets for the harness's untrusted input parsers (#194).

use verona_provider::{partial_json::PartialJson, sse::SseParser};
use verona_skills::skill::Skill;
use verona_syntax::shell::{self, CommandLine};
use verona_tools_patch::Patch;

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

#[test]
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

#[test]
fn fuzz_shell() {
    bolero::check!().for_each(|input: &[u8]| {
        let text = String::from_utf8_lossy(input);
        match shell::parse(&text) {
            CommandLine::Opaque(source) => assert_eq!(source, text),
            CommandLine::Linear(commands) => {
                for command in commands {
                    assert!(text.contains(command.source));
                }
            }
        }
        let _ = shell::command_pattern(&text);
    });
}

#[test]
fn fuzz_frontmatter() {
    bolero::check!().for_each(|input: &[u8]| {
        let text = String::from_utf8_lossy(input);
        let wrapped = format!("---\nname: fixture\ndescription: example\n{text}\n---\nbody");
        for source in [text.as_ref(), &wrapped] {
            if let Ok(skill) = Skill::parse("fixture", source) {
                assert_eq!(skill.metadata.name, "fixture");
                assert!(source.ends_with(&skill.body));
            }
        }
    });
}
