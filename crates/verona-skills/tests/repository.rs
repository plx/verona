//! Check the repository skill at its real path with Verona's parser (#1038).

#![cfg(test)]

use verona_skills::skill::Skill;

#[test]
fn the_root_instructions_link_to_a_valid_coherence_skill() {
    let path = ".agents/skills/verona-coherence/SKILL.md";
    let instructions = include_str!("../../../AGENTS.md");
    assert!(instructions.contains(&format!("]({path})")));
    let manifest = include_str!("../../../.agents/skills/verona-coherence/SKILL.md");
    let skill = Skill::parse("verona-coherence", manifest).expect("repository skill");
    assert_ne!(skill.body.trim(), "");
}
