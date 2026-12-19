//! Run the frontmatter parser test (#194) separately so Cargo names it on early exit (#614).

use verona_skills::skill::Skill;

#[test]
fn fuzz_frontmatter() {
    bolero::check!().for_each(|input: &[u8]| {
        let text = String::from_utf8_lossy(input);
        let wrapped = format!("---\nname: fixture\ndescription: example\n{text}\n---\nbody");
        for source in [text.as_ref(), &wrapped] {
            if let Ok(skill) = Skill::parse("fixture", source) {
                assert_eq!(skill.metadata.name.as_str(), "fixture");
                assert!(source.ends_with(&skill.body));
            }
        }
    });
}
